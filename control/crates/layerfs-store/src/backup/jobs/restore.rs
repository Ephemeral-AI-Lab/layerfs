//! `backup.restore`: a backup as a sqlite Store on the machine whose calls
//! run in this process (`native` on macOS and Linux).
use super::progress::Shown;
use super::restore_lost;
use super::staging::Staging;
use crate::admin::host_worker::handoff;
use crate::admin::record::identity::{Identity, Kind};
use crate::admin::record::intent;
use crate::admin::record::leftovers;
use crate::admin::record::store::{self, StoreKind, StoreRecord};
use crate::admin::stage::stage;
use crate::admin::status::get::hex_text;
use crate::backend::sqlite::family;
use crate::backup::bucket::record::BucketRecord;
use crate::backup::copy as remote;
use crate::backup::copy::guard::Verified;
use crate::backup::copy::link::StoreLink;
use crate::data::project::record::restored::{projects_in_diagnostic, records, Records, Restored};
use crate::Related;
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::record::intent::Op;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, refused, stopped, Outcome};
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// `backup.restore(bucket, file, store)`: the same three names as a
/// create's (`file` is always given by the call).
pub type BackupRestore = super::create::BackupCreate;

/// `backup.restore(bucket, file, store)`: the backup as a sqlite Store on
/// the machine whose calls run in this process ([`here`]): a new Store when
/// `store` does not exist (outcome `created`), else it replaces an idle
/// Store on that machine unchanged since its last
/// backup or restore, by a file that holds all the Store does (outcome
/// `replaced`; `Conflict` otherwise; `InUse`
/// while a process holds it or a Sandbox of its projects runs). A replace
/// is the Store's `op` (`restore`) from its check to its end, uncertain
/// from just before the install's one rename. The download, its checks and
/// the read of its projects happen before the home lock; the lock covers
/// the re-checks, the planning of each project's record, the install and
/// the record writes only. Phases `check`, `download` (bytes), `verify`,
/// `install`.
pub fn restore(
    home: &Path,
    events: &mut Events<'_>,
    request: &BackupRestore,
    users: &dyn crate::StoreUsers,
) -> Outcome {
    if events.stopped() {
        let where_machine =
            crate::admin::record::store::sqlite_machine(home, request.store.as_str())
                .or_else(|| layerfs_machine::in_process().map(str::to_owned));
        return Err(stopped(Some("check"), false, where_machine.as_deref()));
    }
    let related = users.related();
    let home = home.to_path_buf();
    let store = request.store.as_str();
    layerfs_home::names::StoreName::parse(store)?;
    let here_name = here()?;
    // the Store's own directory, before this call writes anything (its
    // staging folder included): a restore installs into the folder a daemon
    // opens, so an existing one must be the same private directory
    // `store.create` and every opener require, refused with its own code and
    // remedy (#570 P1). Absent: the install makes it `0700`, as before.
    if paths::store_dir(&home, store).exists() {
        layerfs_store_service::store::kernel_guard::check(&paths::store_file(&home, store))
            .map_err(|reason| refused("Unsupported", reason.0))?;
    }
    let bucket = request.bucket.as_str();
    let driver = BucketRecord::of(&home, bucket)?.driver(&home)?;
    let stop_flag = events.stop().share();
    let mut existing = StoreRecord::read(&home, store)?;
    let mut where_machine = existing
        .as_ref()
        .and_then(|record| record.sqlite_machine().map(str::to_owned))
        .unwrap_or_else(|| here_name.to_owned());
    if let Some(record) = &existing {
        if record.kind()? == StoreKind::Postgresql {
            return Err(refused(
                "InvalidInput",
                format!("Store {store} is a PostgreSQL database"),
            ));
        }
        let caller = leftovers::Caller::before(related);
        leftovers::clean(&home, store, caller, Some(&stop_flag))
            .map_err(|r| stop_as(Some(&where_machine), "check", false, r))?;
        let touched = StoreRecord::of(&home, store)
            .map_err(|r| stop_as(Some(&where_machine), "check", false, r))?;
        where_machine = touched
            .sqlite_machine()
            .map(str::to_owned)
            .unwrap_or_else(|| here_name.to_owned());
        existing = Some(touched);
    }
    let file = request
        .file
        .clone()
        .or_else(|| {
            let link = existing.as_ref()?.link(bucket)?;
            link.file().map(str::to_owned)
        })
        .unwrap_or_else(|| store.to_owned());
    let mut _lease = None;
    let mut op = None;
    let identity = if let Some(seen) = existing.take() {
        let args = SdkValue::map([
            ("bucket", SdkValue::text(bucket)),
            ("file", SdkValue::text(&file)),
        ]);
        let initial_op = Op::begin(intent::RESTORE, "check", args)?;
        let worker = handoff::observe(&home, &seen);
        let (identity, worker) = family::begin_maintenance_stoppable(
            &home,
            store,
            &initial_op,
            related,
            worker,
            Some(&stop_flag),
            |current| {
                let machine = current.machine()?;
                if machine != here_name {
                    return Err(refused(
                        "Unsupported",
                        format!(
                            "Store {store} is on machine {machine}; a restore replaces a Store on machine {here_name}, whose calls run in this process: move it there first"
                        ),
                    ));
                }
                crate::admin::record::identity::identity_in(current)
            },
        )
        .map_err(|r| stop_as(Some(&where_machine), "check", false, r))?;
        handoff::finish_stoppable(
            &home,
            store,
            &initial_op,
            worker.as_ref(),
            Some(related),
            Some(&stop_flag),
        )
        .map_err(|r| stop_as(Some(&where_machine), "check", false, r))?;
        let pre_run = (|| -> Result<_> {
            let lease =
                family::settle_stoppable(&home, store, related, &initial_op, Some(&stop_flag))?;
            {
                let _lock = layerfs_home::lock::home::take_stoppable(&home, Some(&stop_flag))?;
                let _store = store::lock_stoppable(&home, store, Some(&stop_flag))?;
                let current = StoreRecord::of(&home, store)?;
                if !current
                    .op()
                    .is_some_and(|held| held.id() == initial_op.id() && held.mine())
                {
                    return Err(refused(
                        "Conflict",
                        format!("Store {store} changed meanwhile"),
                    ));
                }
                let pre = || -> Result<()> {
                    replace_precheck(&home, store, &current, related)?;
                    let dest = paths::store_file(&home, store);
                    let linked = current.link(bucket).and_then(|link| link.heads());
                    let now = remote::heads(&dest).ok().map(|h| hex(&h));
                    if linked.is_none() || now != linked {
                        return Err(refused("Conflict", format!("Store {store} changed since its last backup or restore through {bucket}; restore the file under a new name")));
                    }
                    remote::guard::refuse_open(&dest).map_err(|why| refused("InUse", why))
                };
                pre().map_err(|refusal| match refusal.code == "Conflict" {
                    true => restore_lost::under_a_new_name(&home, store, bucket, &file, refusal),
                    false => refusal,
                })?;
                existing = Some(current);
            }
            Ok(lease)
        })();
        _lease = Some(match pre_run {
            Ok(lease) => lease,
            Err(refusal) => {
                let refusal = stop_as(Some(&where_machine), "check", false, refusal);
                let ended = match refusal.code == "Stopped" {
                    true => super::ended::failed(
                        &home,
                        store,
                        &initial_op,
                        (bucket, &file, "restore"),
                        &refusal,
                    ),
                    // any other refusal drops the op, as a clear would
                    false => intent::end_refusal(
                        &home,
                        store,
                        &initial_op,
                        &refusal,
                        false,
                        |record, _| record,
                    ),
                };
                return Err(intent::with_settle(refusal, ended));
            }
        });
        // what a killed `backup create` of it left goes (spec v20)
        super::create::stale_here(&home, store);
        op = Some(initial_op);
        Some(identity)
    } else {
        None
    };
    let ran = run(
        &home,
        events,
        store,
        bucket,
        &file,
        &existing,
        identity,
        driver.as_ref(),
        &mut op,
        related,
        &where_machine,
    );
    let (loaded, projects) = match ran {
        Ok(done) => done,
        Err(refusal) => {
            let ended = match &op {
                Some(op) => {
                    super::ended::failed(&home, store, op, (bucket, &file, "restore"), &refusal)
                }
                None => Ok(()),
            };
            return Err(intent::with_settle(refusal, ended));
        }
    };
    // the first 20; `projects_count` only when there were more
    let (projects, count) = layerfs_home::reply::values::shown_names(&projects);
    Ok(SdkValue::map([
        ("ok", SdkValue::Bool(true)),
        ("projects", projects),
        ("projects_count", count),
        (
            "outcome",
            SdkValue::text(match existing {
                Some(_) => "replaced",
                None => "created",
            }),
        ),
        ("store", SdkValue::text(store)),
        ("bucket", SdkValue::text(bucket)),
        ("file", SdkValue::text(&file)),
        ("size", SdkValue::Int(loaded.bytes as i64)),
        ("sha256", hex_text(&loaded.sha256)),
        (
            "heads_sha256",
            loaded
                .heads
                .as_ref()
                .map(|heads| hex_text(heads))
                .unwrap_or_default(),
        ),
    ]))
}

fn stop_as(
    where_machine: Option<&str>,
    phase: &str,
    committed: bool,
    refusal: SdkRefusal,
) -> SdkRefusal {
    if refusal.code == "Stopped" {
        intent::restopped(stopped(Some(phase), committed, where_machine), &refusal)
    } else {
        refusal
    }
}

/// The restore from its download to its record writes: the Store
/// downloaded, installed and linked, and the names of its projects. With
/// `op` (a replace), the link is written as `op` ends.
#[allow(clippy::too_many_arguments)]
fn run(
    home: &Path,
    events: &mut Events<'_>,
    store: &str,
    bucket: &str,
    file: &str,
    existing: &Option<StoreRecord>,
    identity: Option<Identity>,
    driver: &dyn crate::backup::bucket::Driver,
    op: &mut Option<Op>,
    related: Related,
    where_machine: &str,
) -> Result<(remote::Loaded, Vec<String>)> {
    let cursor = match &identity {
        Some(identity) => identity.cursor_key,
        None => layerfs_home::record::token::random()?,
    };
    let stop_flag = events.stop().share();
    let where_machine = Some(where_machine);
    let mut shown = Shown::new();
    shown.phase(events, "check");
    if events.stopped() {
        return Err(stopped(Some("check"), false, where_machine));
    }
    let mut staging = Staging::make(home, store, Some(&stop_flag))
        .map_err(|r| stop_as(where_machine, "check", false, r))?;
    let staged = staging.dir.join(remote::STORE_FILE);
    stage!("backup.restore", "AfterCheck", events.stopped());
    if let Some(op) = op.as_mut() {
        intent::advance_stop(home, store, op, "download", Some(&stop_flag))
            .map_err(|r| stop_as(where_machine, op.phase(), false, r))?;
    }
    // `download` with its bytes, `verify`, then `install`
    let (loaded, download) = shown
        .transfer_with(
            events,
            || remote::load::fetch(driver, file, &staged, cursor, existing.is_none()),
            |_phase| {
                stage!(
                    when _phase == "verify",
                    "backup.restore",
                    "AfterDownload",
                    stop_flag.load(std::sync::atomic::Ordering::SeqCst)
                );
                stage!(
                    when _phase == "install",
                    "backup.restore",
                    "AfterVerify",
                    stop_flag.load(std::sync::atomic::Ordering::SeqCst)
                );
                Ok(())
            },
        )?
        .map_err(|panic| refused("Failed", panic.0))?
        // the cause alone: what the load left is in `staging`, removed below
        .map_err(|failure| {
            if failure.stopped {
                stopped(
                    Some(shown.current_phase().unwrap_or("download")),
                    false,
                    where_machine,
                )
            } else {
                refused("Failed", failure.cause)
            }
        })?;
    if events.stopped() {
        return Err(stopped(
            Some(shown.current_phase().unwrap_or("verify")),
            false,
            where_machine,
        ));
    }
    let pinned = Verified::new(download.metadata().map_err(failed)?)?;
    let mut record = match (existing, &identity) {
        (Some(record), Some(identity)) => {
            if loaded.binding != identity.binding {
                return Err(refused(
                    "Failed",
                    format!(
                        "the bucket's {file} has another binding ({}), not Store {store}'s",
                        hex(&loaded.binding)
                    ),
                ));
            }
            // the Store is as its link recorded it (`replaceable`): a file
            // with the same heads holds the same history
            let linked = record.link(bucket).and_then(|link| link.heads());
            if linked.is_none() || loaded.heads.map(|heads| hex(&heads)) != linked {
                restore_lost::covered(home, store, bucket, file, &staged)?;
            }
            record.clone()
        }
        _ => StoreRecord::restored(store, here()?, &loaded.binding, &cursor),
    };
    // A full Store service can leave a WAL next to the staged database.
    // Use the same diagnostic reader as project record reconstruction.
    let identity = Identity {
        kind: Kind::Sqlite,
        binding: loaded.binding.clone(),
        cursor_key: cursor,
    };
    let (found, sqlite) = projects_in_diagnostic(&staged, &identity)?;
    let restored = Restored {
        identity,
        file: staged.clone(),
        sqlite: loaded.sqlite.clone().unwrap_or(sqlite),
    };
    // Record one complete install intent before reporting install. The
    // home lock protects publication, and recovery checks the inode.
    if let Some(op) = op.as_mut() {
        stage!("backup.restore", "AfterVerify", events.stopped());
        let args = install_args(bucket, file, pinned.identity, &loaded);
        let next = op.clone().with_args(args).at("install").as_uncertain();
        intent::replace_held(home, store, op, &next, Some(&stop_flag))
            .map_err(|r| stop_as(where_machine, op.phase(), false, r))?;
        record = record.with("op", next.to_record().clone());
        *op = next;
    }
    shown.phase(events, "install");
    let _lock = layerfs_home::lock::home::take_stoppable(home, Some(&stop_flag))
        .map_err(|r| stop_as(where_machine, "install", false, r))?;
    if existing.is_none() {
        require_empty_index(home, store)?;
    }
    let projects = records(home, store, &restored, &found)?;
    let link = StoreLink::new(
        file,
        "restore",
        loaded.bytes,
        &loaded.sha256,
        loaded.heads.as_ref(),
    );
    if events.stopped() {
        return Err(stopped(Some("install"), false, where_machine));
    }
    let install_record = match existing {
        Some(_) => record,
        None => record.with_link(bucket, &link),
    };
    stage!("backup.restore", "BeforeInstall", events.stopped());
    install_stoppable(
        home,
        store,
        bucket,
        existing.as_ref(),
        &install_record,
        &staged,
        pinned,
        existing.is_none().then_some(&projects),
        related,
        Some(&stop_flag),
    )
    .map_err(|r| {
        // A failed rollback must leave the staged hard link for the sweep.
        staging.preserve = r.detail.get("cleanup").is_some();
        stop_as(where_machine, "install", false, r)
    })?;
    stage!("backup.restore", "AfterInstall", events.stopped());
    if existing.is_some() {
        if let Err(refusal) = projects.write(home) {
            return Err(super::ended::replaced(
                home,
                store,
                true,
                op.take(),
                refusal,
            ));
        }
    }
    stage!("backup.restore", "AfterRecords", events.stopped());
    if let Some(committed) = op.take() {
        let written = super::ended::finished_as_it_came(
            home,
            store,
            &committed,
            bucket,
            &link,
            Some(&stop_flag),
        );
        if let Err(refusal) = intent::ended_here(store, &committed, written.clone()) {
            if refusal.code == "Stopped" {
                let stop_refusal = stopped(Some("install"), true, where_machine);
                let ended = super::ended::restore_committed_stopped(
                    home,
                    store,
                    &committed,
                    bucket,
                    &link,
                    &stop_refusal,
                );
                return Err(intent::with_settle(stop_refusal, ended));
            }
            let cause = written.err().unwrap_or(refusal);
            return Err(super::ended::replaced(
                home,
                store,
                true,
                Some(committed),
                cause,
            ));
        }
    } else if events.stopped() {
        return Err(stopped(Some("install"), true, where_machine));
    }
    Ok((loaded, found.into_iter().map(|p| p.name).collect()))
}

/// Installs the downloaded Store `staged` as `store` (under the home lock):
/// a new Store where `existing` is `None`, else it replaces the Store that
/// record names.
///
/// The target's folder is checked again first: the download is a long
/// window, in which `store/<name>` can appear or lose its privacy after the
/// restore's own first check, and `disk::private_dir` keeps an existing
/// folder's mode. This is `store.create`'s guard, its code and its remedy
/// (#570 P1).
pub fn install(
    home: &Path,
    store: &str,
    bucket: &str,
    existing: Option<&StoreRecord>,
    record: &StoreRecord,
    staged: &Path,
    related: Related,
) -> Result<()> {
    install_stoppable(
        home,
        store,
        bucket,
        existing,
        record,
        staged,
        Verified::new(std::fs::symlink_metadata(staged).map_err(failed)?)?,
        None,
        related,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn install_stoppable(
    home: &Path,
    store: &str,
    bucket: &str,
    existing: Option<&StoreRecord>,
    record: &StoreRecord,
    staged: &Path,
    pinned: Verified,
    projects: Option<&Records>,
    related: Related,
    stop: Option<&AtomicBool>,
) -> Result<()> {
    if paths::store_dir(home, store).exists() {
        layerfs_store_service::store::kernel_guard::check(&paths::store_file(home, store))
            .map_err(|reason| refused("Unsupported", reason.0))?;
    }
    // a Store replaced here is checked and replaced under its lock, which
    // the link below takes again
    let store_lock = match &existing {
        Some(_) => Some(crate::admin::record::store::lock_stoppable(
            home, store, stop,
        )?),
        None => None,
    };
    let destination = paths::store_file(home, store);
    let verify = || -> Result<()> {
        for path in [staged, &destination] {
            remote::guard::refuse_open(path).map_err(|why| refused("InUse", why))?;
        }
        if Verified::new(std::fs::symlink_metadata(staged).map_err(failed)?)? != pinned {
            return Err(refused(
                "Conflict",
                "the staged Store changed before install",
            ));
        }
        Ok(())
    };
    let now = StoreRecord::read(home, store)?;
    match (&existing, now) {
        (None, None) if !remote::guard::exists(&destination).map_err(failed)? => {
            require_empty_index(home, store)?;
            disk::private_dir(&paths::store_dir(home, store))?;
            let _store_x = crate::backend::drain::store_x_guard(&destination)?;
            // a link never replaces a Store that appeared meanwhile
            verify()?;
            std::fs::hard_link(staged, &destination).map_err(failed)?;
            // a new Store's project records come before its record, which
            // makes it a Store: once a read sees the Store it sees its
            // projects, whatever stops the restore after (B10)
            let written = match projects {
                Some(projects) => projects.write(home).map(drop),
                None => Ok(()),
            };
            stage!(
                "backup.restore",
                "AfterProjects",
                stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Acquire))
            );
            if let Err(refusal) = written.and_then(|()| record.write(home)) {
                return Err(match unmake(home, store, &destination, pinned.identity) {
                    Ok(()) => refusal,
                    Err(failure) => intent::beside(refusal, intent::Beside::Cleanup, &failure),
                });
            }
            // Unlink the staging link under Store X once the record is written so the
            // installed Store is single-link (`nlink == 1`) before X is released.
            crate::backend::drain::remove_one(staged).map_err(|error| {
                let why = format!(
                    "Store {store} is installed and its record is written, but staging file {} remains: {error}",
                    staged.display()
                );
                refused("Failed", why)
            })?;
        }
        (None, _) => {
            return Err(refused(
                "Exists",
                format!("a Store named {store} was made while this restore downloaded"),
            ));
        }
        (Some(_), None) => {
            return Err(refused(
                "NotFound",
                format!("Store {store} was removed while this restore downloaded"),
            ));
        }
        (Some(admitted), Some(now)) => {
            if now.field("binding") != record.field("binding")
                || now.link(bucket) != admitted.link(bucket)
                || now.field("op") != record.field("op")
            {
                return Err(refused(
                    "Conflict",
                    format!("Store {store} was replaced while this restore downloaded"),
                ));
            }
            replace_precheck(home, store, &now, related)?;
            let _store_x = crate::backend::drain::store_x_guard(&destination)?;
            let linked = now.link(bucket).and_then(|link| link.heads());
            let heads = remote::heads::heads_under(&destination, &_store_x)
                .ok()
                .map(|h| hex(&h));
            if linked.is_none() || heads != linked {
                return Err(refused("Conflict", format!("Store {store} changed since its last backup or restore through {bucket}; restore the file under a new name")));
            }
            // Two unrelated databases can have identical heads, including
            // the empty catalog. Verify the local file's binding as well.
            let binding = now
                .binding()
                .ok_or_else(|| refused("Conflict", "missing Store binding"))?;
            use layerfs_persistence::diagnostic::sqlite_copy_identity_under;
            if !sqlite_copy_identity_under(&destination, binding, &_store_x).map_err(failed)? {
                return Err(refused("Conflict", "the destination Store was replaced"));
            }
            remote::guard::refuse_open(&destination).map_err(|why| refused("InUse", why))?;
            verify()?;
            std::fs::rename(staged, &destination).map_err(failed)?;
        }
    }
    drop(store_lock);
    Ok(())
}

/// Staging swept proven orphan links before download. Any remaining
/// project directory belongs to someone else, even without a Store file.
fn require_empty_index(home: &Path, store: &str) -> Result<()> {
    let path = paths::store_dir(home, store).join("project");
    if remote::guard::exists(&path).map_err(failed)? {
        return Err(refused(
            "Exists",
            format!("Store {store} already has a project directory"),
        ));
    }
    Ok(())
}

/// Removes what a new Store's install made before its record failed (N4):
/// its projects' records and the link to its file, one attempt each; a
/// path already gone is no failure. Answers every removal that failed, for
/// the caller to carry beside its refusal (S4).
fn unmake(home: &Path, store: &str, destination: &Path, pinned: (u64, u64)) -> Result<()> {
    if StoreRecord::read(home, store)?.is_some()
        || file_identity(std::fs::symlink_metadata(destination).map_err(failed)?)? != pinned
    {
        return Err(failed("the linked Store changed before cleanup"));
    }
    let gone = |what: &str, removed: std::io::Result<()>| match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Some(format!("{what}: {error}"))
        }
        _ => None,
    };
    let projects = paths::store_dir(home, store).join("project");
    let left = gone(
        &projects.display().to_string(),
        std::fs::remove_dir_all(&projects),
    )
    .or_else(|| {
        gone(
            &destination.display().to_string(),
            std::fs::remove_file(destination),
        )
    });
    match left {
        None => Ok(()),
        Some(why) => Err(failed(format!("left {why}"))),
    }
}

/// The machine a restore's Store is on: the one whose calls run in this
/// process, which downloads and installs it; `Unsupported` on a host with
/// none, and no other machine is chosen.
fn here() -> Result<&'static str> {
    layerfs_machine::in_process().ok_or_else(|| layerfs_machine::none_in_process("backup.restore"))
}

/// Refuses replacing Store `store` unless it is an idle sqlite Store on the
/// machine whose calls run in this process ([`here`]); closes this process's
/// open copy and checks `related.store_idle`. Final heads and `refuse_open`
/// run after this, under caller-held Store X at replace install.
fn replace_precheck(
    home: &Path,
    store: &str,
    record: &StoreRecord,
    related: Related,
) -> Result<()> {
    let (machine, here) = (record.machine()?, here()?);
    if machine != here {
        return Err(refused("Unsupported", format!("Store {store} is on machine {machine}; a restore replaces a Store on machine {here}, whose calls run in this process: move it there first")));
    }
    // a replace's own `op` (this process's restore) holds nothing here
    if !record.op().is_some_and(|op| op.mine()) {
        record.unblocked()?;
    }
    let destination = paths::store_file(home, store);
    // this process's own open copy closes first
    crate::admin::open::close::close(&destination)?;
    (related.store_idle)(home, store)
}

fn file_identity(meta: std::fs::Metadata) -> Result<(u64, u64)> {
    Ok(Verified::new(meta)?.identity)
}

fn install_args(bucket: &str, file: &str, staged: (u64, u64), loaded: &remote::Loaded) -> SdkValue {
    let mut fields = vec![
        ("bucket", SdkValue::text(bucket)),
        ("file", SdkValue::text(file)),
        (
            "staged",
            SdkValue::map([
                ("dev", SdkValue::text(staged.0.to_string())),
                ("ino", SdkValue::text(staged.1.to_string())),
            ]),
        ),
        ("bytes", SdkValue::Int(loaded.bytes as i64)),
        ("sha256", SdkValue::Bytes(loaded.sha256.to_vec())),
    ];
    if let Some(heads) = &loaded.heads {
        fields.push(("heads", SdkValue::Bytes(heads.to_vec())));
    }
    if let Some(sqlite) = &loaded.sqlite {
        fields.push(("sqlite", SdkValue::text(sqlite)));
    }
    layerfs_home::reply::values::map_of(fields)
}
