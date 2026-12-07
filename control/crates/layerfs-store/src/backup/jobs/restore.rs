//! `backup.restore`: a backup as a sqlite Store on the machine whose calls
//! run in this process (`native` on macOS and Linux).
use super::progress::Shown;
use crate::admin::host_worker::handoff;
use crate::admin::record::identity::{Identity, Kind};
use crate::admin::record::intent;
use crate::admin::record::settle::{self, Caller};
use crate::admin::record::store::{self, StoreKind, StoreRecord};
use crate::admin::status::get::hex_text;
use crate::backend::sqlite::family;
use crate::backup::bucket::connect::write_link_stoppable;
use crate::backup::bucket::record::BucketRecord;
use crate::backup::copy as remote;
use crate::backup::copy::link::StoreLink;
use crate::data::project::record::restored::{records, Found, Restored};
use crate::Related;
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::lock::flock::{try_lock, unlock};
use layerfs_home::record::intent::Op;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, refused, stopped, Outcome};
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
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
/// backup or restore (outcome `replaced`; `Conflict` otherwise; `InUse`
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
        handoff::recover_stoppable(&home, store, intent::RESTORE, None, Some(&stop_flag))
            .map_err(|r| stop_as(Some(&where_machine), "check", false, r))?;
        let _touched = settle::touch_stoppable(&home, store, Caller::Restore, Some(&stop_flag))
            .map_err(|r| stop_as(Some(&where_machine), "check", false, r))?;
        settle::clean_best_effort(&home, store)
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
                current.unheld()?;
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
            None,
            Some(&stop_flag),
        )
        .map_err(|r| stop_as(Some(&where_machine), "check", false, r))?;
        let pre_run = (|| -> Result<_> {
            let lease =
                family::settle_stoppable(&home, store, related, &initial_op, Some(&stop_flag))?;
            {
                let _lock = layerfs_home::lock::home::take_stoppable(&home, Some(&stop_flag))?;
                let _store = store::lock_stoppable(&home, store, Some(&stop_flag))?;
                let mut current = StoreRecord::of(&home, store)?;
                if !current
                    .op()
                    .is_some_and(|held| held.id() == initial_op.id() && held.mine())
                {
                    return Err(refused(
                        "Conflict",
                        format!("Store {store} changed meanwhile"),
                    ));
                }
                replaceable(&home, store, bucket, &current, related)?;
                if settle::leftovers(&current)
                    .iter()
                    .any(|item| item.kind == settle::Kind::RestoreStaging)
                {
                    sweep(&home.join("store"));
                    current = settle::remove_kind(current, settle::Kind::RestoreStaging);
                    current.write(&home)?;
                }
                existing = Some(current);
            }
            Ok(lease)
        })();
        _lease = Some(match pre_run {
            Ok(lease) => lease,
            Err(refusal) => {
                let refusal = stop_as(Some(&where_machine), "check", false, refusal);
                if refusal.code == "Stopped" {
                    super::ended::failed(
                        &home,
                        store,
                        &initial_op,
                        (bucket, &file, "restore"),
                        &refusal,
                    );
                } else {
                    let _ = intent::clear(&home, store, &initial_op);
                }
                return Err(refusal);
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
            if let Some(op) = &op {
                super::ended::failed(&home, store, op, (bucket, &file, "restore"), &refusal);
            }
            return Err(refusal);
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
        stopped(Some(phase), committed, where_machine)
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
    let staging = Staging::make(home, Some(&stop_flag))
        .map_err(|r| stop_as(where_machine, "check", false, r))?;
    let staged = staging.0.join(remote::STORE_FILE);
    if let Some(op) = op.as_mut() {
        intent::advance_stop(home, store, op, "download", Some(&stop_flag))
            .map_err(|r| stop_as(where_machine, op.phase(), false, r))?;
    }
    // `download` with its bytes, `verify`, then `install`
    let loaded = shown
        .transfer_with(
            events,
            || remote::load(driver, file, &staged, cursor),
            |phase| {
                if phase == "install" {
                    if let Some(op) = op.as_mut() {
                        intent::advance_stop(home, store, op, "install", Some(&stop_flag))
                            .map_err(|r| stop_as(where_machine, op.phase(), false, r))?;
                    }
                }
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
    let record = match (existing, &identity) {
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
            record.clone()
        }
        _ => StoreRecord::restored(store, here()?, &loaded.binding, &cursor),
    };
    let found = projects_in(home, store, &record, &staged)?;
    // the restored Store's own authority and the file it is installed as, as
    // `project.init` records them; the staged file becomes the installed one
    let restored = Restored {
        identity: Identity {
            kind: Kind::Sqlite,
            binding: match &identity {
                Some(identity) => identity.binding.clone(),
                None => loaded.binding.clone(),
            },
            cursor_key: cursor,
        },
        file: staged.clone(),
        sqlite: loaded
            .sqlite
            .clone()
            .unwrap_or_else(|| found.sqlite.clone()),
    };
    // what each project's record becomes is decided under the home lock the
    // record writes take, and before the install: a record that cannot be
    // rebuilt refuses the restore with the Store not yet installed, rather
    // than installing one and leaving a record short
    if let Some(op) = op.as_mut() {
        if op.phase() != "install" {
            intent::advance_stop(home, store, op, "install", Some(&stop_flag))
                .map_err(|r| stop_as(where_machine, op.phase(), false, r))?;
        }
    }
    shown.phase(events, "install");
    let _lock = layerfs_home::lock::home::take_stoppable(home, Some(&stop_flag))
        .map_err(|r| stop_as(where_machine, "install", false, r))?;
    let projects = records(home, store, &restored, &found.projects)?;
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
    let staged_id = file_identity(&staged)?;
    let args = install_args(bucket, file, staged_id, &loaded);
    let (install_record, new_op) = match op.as_mut() {
        Some(op) => {
            // from here a killed restore may or may not have replaced the Store:
            // its `op` is uncertain, so a gone owner leaves it unresolved
            let next = op.clone().with_args(args).at("install").as_uncertain();
            intent::replace_stop(home, store, op.id(), Some(&next), Some(&stop_flag))
                .map_err(|r| stop_as(where_machine, "install", false, r))?;
            *op = next;
            (record.clone(), None)
        }
        None => {
            let new_op = Op::begin(intent::RESTORE, "install", args)?.as_uncertain();
            let with_op = record.clone().with(
                layerfs_home::record::intent::FIELD,
                new_op.to_record().clone(),
            );
            (with_op, Some(new_op))
        }
    };
    install_stoppable(
        home,
        store,
        bucket,
        existing.as_ref(),
        &install_record,
        &staged,
        related,
        Some(&stop_flag),
    )
    .map_err(|r| stop_as(where_machine, "install", false, r))?;
    if let Some(new_op) = new_op {
        *op = Some(new_op);
    }
    let projects = match projects.write(home) {
        Ok(written) => written,
        Err(refusal) => {
            if let Some(committed) = op.take() {
                intent::leave(home, store, &committed, &refusal.message);
            }
            return Err(refusal);
        }
    };
    match op.take() {
        Some(committed) => {
            if let Err(refusal) = super::ended::finished_stoppable(
                home,
                store,
                &committed,
                bucket,
                &link,
                Some(&stop_flag),
            ) {
                if refusal.code == "Stopped" {
                    let stop_refusal = stopped(Some("install"), true, where_machine);
                    super::ended::restore_committed_stopped(
                        home,
                        store,
                        &committed,
                        bucket,
                        &link,
                        &stop_refusal,
                    );
                    return Err(stop_refusal);
                }
                intent::leave(home, store, &committed, &refusal.message);
                return Err(refusal);
            }
        }
        None => write_link_stoppable(home, store, bucket, link, Some(&stop_flag))
            .map_err(|r| stop_as(where_machine, "install", true, r))?,
    }
    let names = match projects {
        SdkValue::List(names) => names
            .iter()
            .filter_map(|name| match name {
                SdkValue::Text(name) => Some(name.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Ok((loaded, names))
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
    install_stoppable(home, store, bucket, existing, record, staged, related, None)
}

#[allow(clippy::too_many_arguments)]
fn install_stoppable(
    home: &Path,
    store: &str,
    bucket: &str,
    existing: Option<&StoreRecord>,
    record: &StoreRecord,
    staged: &Path,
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
    let now = StoreRecord::read(home, store)?;
    match (&existing, now) {
        (None, None) if !destination.exists() => {
            disk::private_dir(&paths::store_dir(home, store))?;
            // a link never replaces a Store that appeared meanwhile
            std::fs::hard_link(staged, &destination).map_err(failed)?;
            if let Err(refusal) = record.write(home) {
                let _ = std::fs::remove_file(&destination);
                return Err(refusal);
            }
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
        (Some(_), Some(now)) => {
            if now.field("binding") != record.field("binding") {
                return Err(refused(
                    "Conflict",
                    format!("Store {store} was replaced while this restore downloaded"),
                ));
            }
            replaceable(home, store, bucket, &now, related)?;
            std::fs::rename(staged, &destination).map_err(failed)?;
        }
    }
    drop(store_lock);
    Ok(())
}

/// A restore's own download folder, `store/.restore-<random>/` (hidden from
/// the Store names, and on the home's filesystem so the install is one
/// rename); removed with whatever it still holds when the restore ends.
/// The restore holds an `flock` on the folder's `lock` file throughout, so
/// the lock says whether a restore runs ([`downloading`]), and a folder
/// whose lock can be taken belongs to a restore that ended without removing
/// it (killed): the next restore removes it.
struct Staging(std::path::PathBuf, File);

impl Staging {
    fn make(home: &Path, stop: Option<&AtomicBool>) -> Result<Self> {
        let random = layerfs_home::record::token::random()?;
        let parent = home.join("store");
        let dir = parent.join(format!(".restore-{}", hex(&random[..12])));
        // a home moved since this call began (`home.move` saw no restore
        // yet) is refused here, before and again under the home lock, rather
        // than remade at the old path with a download in it
        let moved = || {
            refused(
                "Failed",
                format!("{} is no longer a LayerFS home; it moved", home.display()),
            )
        };
        if !home.join("layerfs.json").is_file() {
            return Err(moved());
        }
        // under the home lock no folder is between its creation and its lock
        let _lock = layerfs_home::lock::home::take_stoppable(home, stop)?;
        if !home.join("layerfs.json").is_file() {
            return Err(moved());
        }
        sweep(&parent);
        disk::private_dir(&dir)?;
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("lock"))
            .map_err(failed)?;
        if !try_lock(&lock, true).map_err(failed)? {
            return Err(failed("a new restore folder's lock is held"));
        }
        Ok(Self(dir, lock))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        unlock(&self.1);
    }
}

/// The folder a restore is downloading into, when one is. A restore into a
/// new Store holds no lease and writes no record before its install: its
/// folder's lock, held from the folder's making to the restore's end, is
/// what says it runs. `home.move` asks under the home lock, which a restore
/// takes to make its folder and again to install, so a move that finds
/// none meets no folder appearing under it.
pub fn downloading(home: &Path) -> Result<Option<std::path::PathBuf>> {
    for dir in folders(&home.join("store")) {
        if let Some(lock) = lock_of(&dir) {
            if !free(&dir, &lock)? {
                return Ok(Some(dir));
            }
        }
    }
    Ok(None)
}

/// Removes the restore folders under `parent` whose restore has ended: their
/// lock can be taken. Also removes any orphan hard link left when a new-Store
/// restore was killed between `hard_link` and `record.write`. A folder without
/// a lock file is left alone. The lock is held from the probe until the folder
/// and its orphan links are gone, so a restore that starts meanwhile cannot
/// have its folder swept out from under it; [`free`] only probes, for
/// [`downloading`], where nothing is removed.
pub(crate) fn sweep(parent: &Path) {
    for dir in folders(parent) {
        let Some(lock) = lock_of(&dir) else {
            continue;
        };
        if try_lock(&lock, true).unwrap_or(false) {
            sweep_orphan_link(parent, &dir);
            let _ = std::fs::remove_dir_all(&dir);
            unlock(&lock);
        }
    }
}

/// The restore folders under `store/`, by their `.restore-` name.
fn folders(parent: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| {
            dir.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".restore-"))
        })
        .collect()
}

/// The lock file of restore folder `dir`, when it can be opened.
fn lock_of(dir: &Path) -> Option<File> {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("lock"))
        .ok()
}

/// Whether the lock of restore folder `dir` can be taken, so no restore
/// holds it; a lock that can be taken is released again. Only for callers
/// that remove nothing, such as [`downloading`]; [`sweep`] takes the lock
/// itself and holds it until the folder is gone.
fn free(dir: &Path, lock: &File) -> Result<bool> {
    match try_lock(lock, true) {
        Ok(taken) => {
            if taken {
                unlock(lock);
            }
            Ok(taken)
        }
        Err(error) => Err(failed(format!("{}: {error}", dir.join("lock").display()))),
    }
}

fn sweep_orphan_link(parent: &Path, dir: &Path) {
    use std::os::unix::fs::MetadataExt;
    let staged = dir.join(remote::STORE_FILE);
    let Ok(staged_meta) = std::fs::symlink_metadata(&staged) else {
        return;
    };
    if !staged_meta.is_file() || staged_meta.nlink() <= 1 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let store_dir = entry.path();
        if !std::fs::symlink_metadata(&store_dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if store_dir.join("record.json").exists() {
            continue;
        }
        let dest = store_dir.join(remote::STORE_FILE);
        let Ok(dest_meta) = std::fs::symlink_metadata(&dest) else {
            continue;
        };
        if dest_meta.dev() == staged_meta.dev()
            && dest_meta.ino() == staged_meta.ino()
            && std::fs::remove_file(&dest).is_ok()
        {
            let _ = std::fs::remove_dir(&store_dir);
        }
    }
}

/// The machine a restore's Store is on: the one whose calls run in this
/// process, which downloads and installs it; `Unsupported` on a host with
/// none, and no other machine is chosen.
fn here() -> Result<&'static str> {
    layerfs_machine::in_process().ok_or_else(|| layerfs_machine::none_in_process("backup.restore"))
}

/// Refuses replacing Store `store` unless it is an idle sqlite Store on
/// the machine whose calls run in this process ([`here`]), unchanged since
/// its last backup or restore through `bucket`. Under the home lock and
/// the Store's lock.
fn replaceable(
    home: &Path,
    store: &str,
    bucket: &str,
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
    (related.store_idle)(home, store)?;
    let linked = record.link(bucket).and_then(|link| link.heads());
    let now = remote::heads(&destination).ok().map(|h| hex(&h));
    if linked.is_none() || now != linked {
        return Err(refused(
            "Conflict",
            format!("Store {store} changed since its last backup or restore through {bucket}; back it up first or restore under a new name"),
        ));
    }
    // every opener (a daemon, a mounted Workspace, an SDK process) holds
    // SQLite's sidecars while the Store is open
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = destination.as_os_str().to_owned();
        sidecar.push(suffix);
        if std::path::Path::new(&sidecar).exists() {
            return Err(refused(
                "InUse",
                format!("Store {store} is open (its {suffix} exists)"),
            ));
        }
    }
    Ok(())
}

/// What the restored Store file holds, read before it is installed: its
/// projects and the SQLite version that opened the file here.
struct Listing {
    projects: Vec<Found>,
    sqlite: String,
}

/// [`Listing`] of the Store file `file`: read on a connection of this
/// call's own that is closed before this returns.
fn projects_in(home: &Path, store: &str, record: &StoreRecord, file: &Path) -> Result<Listing> {
    let open = crate::admin::open::args::OpenArgs {
        home: Some(home.to_path_buf()),
        store: Some(store.to_owned()),
        store_record: Some(record.to_record().clone()),
        store_path: Some(file.display().to_string()),
        ..Default::default()
    };
    crate::admin::open::service::with_service(&open, |service| {
        // each project's own line of Layers: `main`, through its name index
        let projects = service
            .store
            .published(crate::data::project::record::restored::found_in)
            .map_err(failed)?;
        Ok(Listing {
            projects,
            sqlite: service.opened.sqlite_version.clone(),
        })
    })
}

fn file_identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).map_err(failed)?;
    Ok((meta.dev(), meta.ino()))
}

fn file_identity_if_exists(path: &Path) -> Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some((meta.dev(), meta.ino()))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error)),
    }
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

fn parse_u64(value: Option<&SdkValue>) -> Option<u64> {
    match value? {
        SdkValue::Text(text) => text.parse().ok(),
        SdkValue::Int(n) => u64::try_from(*n).ok(),
        _ => None,
    }
}

fn staged_identity(args: &SdkValue) -> Option<(u64, u64)> {
    let staged = args.get("staged")?;
    Some((parse_u64(staged.get("dev"))?, parse_u64(staged.get("ino"))?))
}

enum InstallState {
    After,
    BeforeKnown,
    BeforeUnknown,
}

fn settled_state(
    destination: &Path,
    record: &StoreRecord,
    bucket: &str,
    op: &Op,
) -> Result<InstallState> {
    let resolved_not_installed = op.phase() == "install" || !op.uncertain();
    let Some(current) = file_identity_if_exists(destination)? else {
        return Ok(if resolved_not_installed {
            InstallState::BeforeKnown
        } else {
            InstallState::BeforeUnknown
        });
    };
    if let Some(staged) = staged_identity(op.args()) {
        return Ok(if current == staged {
            InstallState::After
        } else if resolved_not_installed {
            InstallState::BeforeKnown
        } else {
            InstallState::BeforeUnknown
        });
    }
    if !op.uncertain() {
        return Ok(InstallState::BeforeKnown);
    }
    let linked = record.link(bucket).and_then(|link| link.heads());
    let now = remote::heads(destination).map_err(failed)?;
    Ok(if linked.as_deref() != Some(hex(&now).as_str()) {
        InstallState::After
    } else if op.uncertain() {
        InstallState::BeforeUnknown
    } else {
        InstallState::BeforeKnown
    })
}

fn settled_link(record: &StoreRecord, bucket: &str, file: &str, op: &Op) -> Option<StoreLink> {
    let bytes = op
        .args()
        .get_int("bytes")
        .and_then(|n| u64::try_from(n).ok());
    let sha256 = match op.args().get("sha256") {
        Some(SdkValue::Bytes(bytes)) => <[u8; 32]>::try_from(bytes.as_slice()).ok(),
        Some(SdkValue::Text(text)) => crate::backup::bucket::pieces::parse_hex32(text),
        _ => None,
    };
    let heads = match op.args().get("heads") {
        Some(SdkValue::Bytes(bytes)) => <[u8; 32]>::try_from(bytes.as_slice()).ok(),
        Some(SdkValue::Text(text)) => crate::backup::bucket::pieces::parse_hex32(text),
        _ => None,
    };
    if let (Some(bytes), Some(sha256)) = (bytes, sha256) {
        return Some(StoreLink::new(
            file,
            "restore",
            bytes,
            &sha256,
            heads.as_ref(),
        ));
    }
    let existing = record.link(bucket)?.to_record().clone();
    let fields = match existing {
        SdkValue::Map(entries) => SdkValue::Map(
            entries
                .into_iter()
                .filter(|(k, _)| k != crate::admin::status::get::ATTEMPT)
                .collect(),
        ),
        other => other,
    };
    Some(StoreLink::from_record(fields))
}

/// Decides a dead owner's `backup.restore` intent by comparing `store.sqlite`'s
/// `(dev, ino)` against `op.args.staged` (#225 step 2).
pub(crate) fn settle(
    home: &Path,
    record: &StoreRecord,
    op: &Op,
) -> Result<Option<crate::admin::record::settle::Settled>> {
    if op.owner_alive() || op.name() != intent::RESTORE || op.phase() == intent::WORKER_CLOSE {
        return Ok(None);
    }
    let Ok(store_ref) = record.store_ref() else {
        return Ok(None);
    };
    let Ok(machine) = store_ref.machine() else {
        return Ok(None);
    };
    if !matches!(
        crate::admin::route::executor::plan(home, store_ref),
        Ok(crate::admin::route::executor::Executor::Local)
    ) {
        return Ok(None);
    }
    let Some(bucket) = op.args().get_text("bucket") else {
        return Ok(Some(crate::admin::record::settle::Settled {
            record: record.clone(),
            left: Vec::new(),
            projects: None,
        }));
    };
    let file = op.args().get_text("file").unwrap_or_else(|| record.name());
    let destination = paths::store_file(home, record.name());
    let state = settled_state(&destination, record, bucket, op)?;
    let at = disk::now_ms();
    let left = if op.phase() != "check" || op.uncertain() {
        vec![crate::admin::record::settle::Leftover {
            kind: crate::admin::record::settle::Kind::RestoreStaging,
            on: machine.to_owned(),
            by: op.id().to_owned(),
            at,
        }]
    } else {
        Vec::new()
    };
    let stopped = match state {
        InstallState::BeforeKnown => true,
        InstallState::BeforeUnknown => false,
        InstallState::After => {
            let identity = crate::admin::record::identity::identity_in(record)?;
            let (found_projects, found_sqlite) =
                crate::data::project::record::restored::projects_in_diagnostic(
                    &destination,
                    &identity,
                )?;
            let sqlite = op
                .args()
                .get_text("sqlite")
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or(found_sqlite);
            let restored = Restored {
                identity,
                file: destination.clone(),
                sqlite,
            };
            let projects = records(home, record.name(), &restored, &found_projects)?;
            let record = match settled_link(record, bucket, file, op) {
                Some(link) => record.clone().with_link(bucket, &link),
                None => record.clone(),
            };
            return Ok(Some(crate::admin::record::settle::Settled {
                record,
                left,
                projects: Some(projects),
            }));
        }
    };
    let message = super::ended::attempt_message_known(op, stopped);
    let link =
        StoreLink::with_attempt(record.link(bucket), file, intent::word(op.name()), &message);
    Ok(Some(crate::admin::record::settle::Settled {
        record: record.clone().with_link(bucket, &link),
        left,
        projects: None,
    }))
}
