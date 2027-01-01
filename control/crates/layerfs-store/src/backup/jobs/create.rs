//! `backup.create`: a snapshot on the Store's machine, uploaded by this process.
use super::progress::Shown;
use crate::admin::open::lease;
use crate::admin::record::intent;
use crate::admin::record::leftovers;
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor};
use crate::admin::stage::stage;
use crate::admin::status::get::hex_text;
use crate::backend::sqlite::step_request::{StepFrame, StoreStep};
use crate::backend::sqlite::step_run::CHUNK;
use crate::backup::bucket::record::{remote_error, BucketRecord};
use crate::backup::bucket::{pieces, Driver, Metadata, RemoteError, Stat};
use crate::backup::copy as remote;
use crate::backup::copy::link::{StoreLink, SENDING};
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::lock::flock::{try_lock, unlock};
use layerfs_home::reply::events::{Events, Stop};
use layerfs_home::reply::outcome::{failed, refused, stopped, Outcome};
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Metadata key naming the home and machine a backup came from,
/// `<home id>/<machine>`.
const EXPORTED_FROM: &str = "layerfs-exported-from";

/// What the bucket must hold for a create: the copy this home last moved
/// through the Store's link to that file, or nothing. A link that records
/// no sha256 knows no copy, so the file must be absent. The copy of that
/// file an earlier create began to send is this home's too: that create may
/// have been killed, or lost its answer, after its upload replaced the
/// bucket's copy.
fn expected(record: &StoreRecord, bucket: &str, file: &str) -> Expected {
    let link = record.link(bucket);
    let sending = link.as_ref().and_then(|link| link.sending(file));
    let last = match link.filter(|link| link.file() == Some(file)) {
        Some(link) => link
            .sha256()
            .map_or(remote::Expected::Absent, remote::Expected::Sha256),
        None => remote::Expected::Absent,
    };
    Expected { last, sending }
}

/// The copies a create may replace: [`expected`].
#[derive(Clone, Copy)]
struct Expected {
    last: remote::Expected,
    sending: Option<[u8; 32]>,
}

/// `backup.create(store, bucket, file?)`, and `backup.restore`'s too. The
/// names are checked where each call checked them.
#[derive(Clone, Debug, Default)]
pub struct BackupCreate {
    /// The Store.
    pub store: String,
    /// The connected bucket.
    pub bucket: String,
    /// The bucket file, the Store's name (or its link's file) by default.
    pub file: Option<String>,
}

/// `backup.create(store, bucket, file?)`: the Store's machine stages a
/// consistent snapshot beside the Store (`store.file` `stage`, in this
/// process for a machine whose calls run here); this process uploads it with its sha256, heads,
/// binding and `layerfs-exported-from`. A worker's snapshot comes here in
/// pieces first: the worker never sees the key. The backup is the Store's
/// `op` (`backup`) from its check to its end ([`intent`]); phases `check`,
/// `snapshot`, `send` (from a machine, bytes), `hash` and `upload` (bytes).
pub fn create(home: &Path, events: &mut Events<'_>, request: &BackupCreate) -> Outcome {
    create_with(home, events, request, crate::users::LEASES)
}

/// [`create`], its leftover cleanup checking `related` (C2).
pub fn create_with(
    home: &Path,
    events: &mut Events<'_>,
    request: &BackupCreate,
    related: crate::Related,
) -> Outcome {
    if events.stopped() {
        let where_machine =
            crate::admin::record::store::sqlite_machine(home, request.store.as_str());
        return Err(stopped(Some("check"), false, where_machine.as_deref()));
    }
    let home = home.to_path_buf();
    let (store, bucket) = (request.store.as_str(), request.bucket.as_str());
    let file = request.file.as_deref().unwrap_or(store).to_owned();
    let bucket_record = BucketRecord::of(&home, bucket)?;
    let record = StoreRecord::read(&home, store)?
        .ok_or_else(|| refused("NotFound", format!("no Store named {store}")))?;
    // the record parsed once (R4)
    let store_ref = record.store_ref()?;
    if let StoreRef::Postgres { .. } = store_ref {
        return Err(refused(
            "InvalidInput",
            format!("Store {store} is a PostgreSQL database; back it up with PostgreSQL's tools"),
        ));
    }
    record.unblocked()?;
    let driver = bucket_record.driver(&home)?;
    let machine = store_ref.machine()?.to_owned();
    let stop_flag = events.stop().share();
    let mut executor = executor::plan(&home, store_ref)?;
    let identity = crate::admin::record::identity::identity_in(&record)?;
    let home_id = disk::ensure(&home)?.id;
    let object = remote::store_object(&file).map_err(|why| refused("InvalidInput", why))?;
    let local_steps = matches!(executor, Executor::Local);
    // A move or replacement may have won while the executor was planned.
    // Never stage or clean up on the strength of that earlier record alone.
    stage!("backup.create", "BeforeLease", events.stopped());
    let (_lease, admitted) = lease::claim(&home, store)?;
    if admitted.store_ref()? != store_ref || admitted.binding() != record.binding() {
        return Err(refused(
            "Conflict",
            format!("Store {store} moved or was replaced before backup admission"),
        ));
    }
    drop(admitted);
    drop(record);
    let _creating = Creating::take(&home, store)?;
    // a machine whose calls run here stages beside the Store; a worker's
    // copy comes here
    let local = match local_steps {
        true => {
            let mut name = paths::store_file(&home, store).into_os_string();
            name.push(".backup");
            std::path::PathBuf::from(name)
        }
        false => paths::store_dir(&home, store).join("backup.staging"),
    };
    // what ended operations left goes first (J2): a staged copy elsewhere
    // stays recorded when it cannot be removed, its failure in
    // `sweep.jsonl`; the one on the Store's own machine, where this call
    // stages, must go, or the call is refused, as for a record that cannot
    // be written; only then does its entry leave the record (S4, F6)
    let caller = leftovers::Caller {
        kinds: leftovers::Kinds::NotStagedOn(&machine),
        creating: true,
        ..leftovers::Caller::before(related)
    };
    leftovers::clean(&home, store, caller, Some(&stop_flag))
        .and_then(|()| leftovers::unstage_backup(&home, store, &machine, Some(&mut executor)))
        .and_then(|()| leftovers::remove_backup_staged(&home, store, &machine))
        .map_err(|refusal| stop_as(&machine, "check", false, refusal))?;
    let record = StoreRecord::of(&home, store)
        .map_err(|refusal| stop_as(&machine, "check", false, refusal))?;
    let expected = expected(&record, bucket, &file);
    // a Store unchanged since its link last moved this file, whose copy the
    // bucket still holds, is not sent again: one stat, no `op` (#1240)
    let same = unchanged(
        &home,
        &record,
        (bucket, &file, &object),
        driver.as_ref(),
        &home_id,
        &mut executor,
    )?;
    if let Some(answer) = same {
        return Ok(answer);
    }
    let args = SdkValue::map([
        ("bucket", SdkValue::text(bucket)),
        ("file", SdkValue::text(&file)),
    ]);
    let mut op = intent::begin_stop(
        &home,
        store,
        intent::BACKUP,
        "check",
        args,
        Some(&stop_flag),
    )
    .map_err(|refusal| stop_as(&machine, "check", false, refusal))?;
    let mut shown = Shown::new();
    shown.phase(events, "check");
    // Keep one admitted record for staging, every piece and cleanup.
    let mut frame = StepFrame {
        store: store.to_owned(),
        store_record: Some(record.into_record()),
        step: StoreStep::Stage,
    };
    let mut step = |step| {
        frame.step = step;
        crate::backend::sqlite::family::step(&home, &mut executor, &frame)
    };
    let result = (|| {
        if events.stopped() {
            return Err(stopped(Some("check"), false, Some(&machine)));
        }
        check(
            driver.as_ref(),
            &object,
            &file,
            expected,
            &home_id,
            &identity.binding,
        )?;
        if events.stopped() {
            return Err(stopped(Some("check"), false, Some(&machine)));
        }
        stage!("backup.create", "AfterCheck", events.stopped());
        intent::advance_stop(&home, store, &mut op, "snapshot", Some(&stop_flag))
            .map_err(|refusal| stop_as(&machine, op.phase(), false, refusal))?;
        shown.phase(events, "snapshot");
        let staged = events.run_alive("snapshot", || step(StoreStep::Stage))??;
        stage!("backup.create", "AfterSnapshot", events.stopped());
        if events.stopped() {
            return Err(stopped(Some("snapshot"), false, Some(&machine)));
        }
        if !local_steps {
            let total = staged.get_int("bytes").map(|n| n as u64);
            shown.bytes(events, "send", 0, total);
            let stop = events.stop().clone();
            fetch_staged(&mut step, &local, &machine, &stop, &mut |done| {
                shown.bytes(events, "send", done, total)
            })?;
            stage!("backup.create", "AfterSend", events.stopped());
            if events.stopped() {
                return Err(stopped(Some("send"), false, Some(&machine)));
            }
        }
        let heads = staged.get_text("heads").and_then(pieces::parse_hex32);
        let mut metadata = Metadata::from([
            (
                remote::object::SQLITE_VERSION.to_owned(),
                staged.get_text("sqlite").unwrap_or("").to_owned(),
            ),
            (remote::object::BINDING.to_owned(), hex(&identity.binding)),
            (EXPORTED_FROM.to_owned(), format!("{home_id}/{machine}")),
        ]);
        if let Some(heads) = &heads {
            metadata.insert(remote::HEADS.to_owned(), hex(heads));
        }
        // If a prior PUT landed but its reply was lost, the object we
        // are about to replace is now known. Keep it alongside our new
        // sending marker in case this request never commits.
        let mut observed = check(
            driver.as_ref(),
            &object,
            &file,
            expected,
            &home_id,
            &identity.binding,
        )?;
        // Send and hash are progress only. The next backup owns the
        // fixed staging slots under backup.lock. Record the digest before
        // sending so a lost upload reply still identifies our object.
        let mut announce = |bytes: u64, sha256: &[u8; 32]| {
            stage!(
                "backup.create",
                "AfterHash",
                stop_flag.load(std::sync::atomic::Ordering::SeqCst)
            );
            // Check the digest we will actually record, before any upload.
            if staged.get_text("sha256") != Some(hex(sha256).as_str())
                || staged.get_int("bytes").and_then(|n| u64::try_from(n).ok()) != Some(bytes)
            {
                return Err(RemoteError::Integrity(
                    if local_steps {
                        "the staged copy is not the local snapshot"
                    } else {
                        "the staged copy is not the snapshot the worker made"
                    }
                    .to_owned(),
                ));
            }
            // A process killed after the PUT cannot report its result.
            let uploading = op.clone().at("upload").as_uncertain();
            super::ended::sending_stoppable(
                &home,
                store,
                &uploading,
                (bucket, &file, observed.take()),
                bytes,
                sha256,
                Some(&stop_flag),
            )
            .map_err(|refusal| {
                if refusal.code == "Stopped" {
                    RemoteError::Stopped
                } else {
                    RemoteError::Local(refusal.message)
                }
            })?;
            op = uploading;
            stage!(
                "backup.create",
                "AfterAnnounce",
                stop_flag.load(std::sync::atomic::Ordering::SeqCst)
            );
            #[cfg(feature = "store-fault")]
            crate::admin::fault::hit(crate::admin::fault::FaultPoint::BackupTransferAfterSending);
            Ok(())
        };
        // `hash`, then `upload` with its bytes
        let moved = shown
            .transfer(events, || {
                pieces::upload_announced(driver.as_ref(), &object, &local, &metadata, &mut announce)
            })?
            // a panic: `Uncertain` once `sending` was recorded, else `Local`
            .map_err(|panic| {
                if op.phase() == "upload" {
                    RemoteError::Uncertain(panic.0)
                } else {
                    RemoteError::Local(panic.0)
                }
            })
            .and_then(|outcome| outcome)
            .map_err(|err| match err {
                RemoteError::Stopped => stopped(
                    Some(shown.current_phase().unwrap_or("upload")),
                    false,
                    Some(&machine),
                ),
                RemoteError::Integrity(why) if op.phase() != "upload" => refused("Failed", why),
                other => remote_error(other),
            })?;
        Ok((moved, heads))
    })();
    if !local_steps {
        if let Err(error) = std::fs::remove_file(&local) {
            if error.kind() != std::io::ErrorKind::NotFound {
                disk::log_swept(&home, "backup_staging", &local, &Err(error.to_string()));
            }
        }
    }
    // The snapshot intent precedes staging, even if the worker lost its answer.
    if matches!(op.phase(), "snapshot" | "upload") {
        if let Err(error) = step(StoreStep::Unstage) {
            disk::log_swept(
                &home,
                "backup_staging",
                Path::new(&machine),
                &Err(error.message),
            );
        }
    }
    let (moved, heads) = match result {
        Ok(done) => done,
        Err(refusal) => {
            let ended =
                super::ended::failed(&home, store, &op, (bucket, &file, "create"), &refusal);
            return Err(intent::with_settle(refusal, ended));
        }
    };
    stage!("backup.create", "AfterUpload", events.stopped());
    let saved = StoreLink::new(&file, "create", moved.bytes, &moved.sha256, heads.as_ref());
    if let Err(refusal) =
        super::ended::finished_stoppable(&home, store, &op, bucket, &saved, Some(&stop_flag))
    {
        if refusal.code == "Stopped" {
            let stop_refusal = stopped(Some(op.phase()), true, Some(&machine));
            let ended =
                super::ended::failed(&home, store, &op, (bucket, &file, "create"), &stop_refusal);
            return Err(intent::with_settle(stop_refusal, ended));
        }
        return Err(super::ended::uploaded(refusal, bucket, &file, &object));
    }
    Ok(SdkValue::map([
        ("file", SdkValue::text(&file)),
        ("size", SdkValue::Int(moved.bytes as i64)),
        ("outcome", SdkValue::text("created")),
        ("store", SdkValue::text(store)),
        ("bucket", SdkValue::text(bucket)),
        ("object", SdkValue::text(&object)),
        ("sha256", hex_text(&moved.sha256)),
        (
            "heads_sha256",
            heads
                .as_ref()
                .map(|heads| hex_text(heads))
                .unwrap_or_default(),
        ),
    ]))
}

/// The backup is finished and the uploaded copy is committed; keep it when
/// stop interrupts while acquiring the Store lock.
fn stop_as(machine: &str, phase: &str, committed: bool, refusal: SdkRefusal) -> SdkRefusal {
    if refusal.code == "Stopped" {
        intent::restopped(stopped(Some(phase), committed, Some(machine)), &refusal)
    } else {
        refusal
    }
}

/// What a killed create left of Store `store` in this process's home (on
/// the machine whose calls run here), removed by a
/// move or a restore that replaces it: its two staged snapshots in the
/// home, under the create lock taken without waiting. The caller holds the
/// Store's lease. A create that runs keeps them; nothing here fails the
/// restore, and each removal is a line of `log/sweep.jsonl`.
pub(crate) fn stale_here(home: &Path, store: &str) {
    let _ = clear_staging(home, store);
}

/// Before moving, keep the source authoritative if its staging bytes
/// cannot be retired. A restore in place may defer cleanup to the next backup.
pub(crate) fn clear_staging(home: &Path, store: &str) -> Result<()> {
    let _creating = Creating::take(home, store)?;
    let mut file = paths::store_file(home, store).into_os_string();
    file.push(".backup");
    let dir = paths::store_dir(home, store);
    for path in [dir.join("backup.staging"), std::path::PathBuf::from(file)] {
        match std::fs::remove_file(&path) {
            Ok(()) => disk::log_swept(home, "backup_staging", &path, &Ok(None)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                disk::log_swept(home, "backup_staging", &path, &Err(error.to_string()));
                return Err(failed(error));
            }
        }
    }
    Ok(())
}

/// One create of a Store at a time in a home, since each stages its snapshot
/// at the same path: an `flock` on `store/<s>/backup.lock`, taken without
/// waiting and held until the create ends (a killed create's goes with it).
/// A create that takes it removes what a killed one left
/// (`settle::unstage_backup`); so does a restore that replaces the Store.
pub struct Creating(std::fs::File);

impl Creating {
    /// Takes the lock without waiting; `Busy` while a create holds it.
    pub fn take(home: &Path, store: &str) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(paths::store_dir(home, store).join("backup.lock"))
            .map_err(failed)?;
        if !try_lock(&file, true).map_err(failed)? {
            return Err(refused(
                "Busy",
                format!("another backup.create of Store {store} is running; nothing was changed"),
            ));
        }
        Ok(Self(file))
    }
}

impl Drop for Creating {
    fn drop(&mut self) {
        unlock(&self.0);
    }
}

/// Copies the snapshot a worker staged to `local`, in pieces of [`CHUNK`],
/// telling `sent` the bytes copied after each.
fn fetch_staged(
    step: &mut impl FnMut(StoreStep) -> Outcome,
    local: &Path,
    machine: &str,
    stop: &Stop,
    sent: &mut dyn FnMut(u64),
) -> Result<()> {
    let mut out = std::fs::File::create(local).map_err(failed)?;
    let mut offset = 0u64;
    loop {
        if stop.requested() {
            return Err(stopped(Some("send"), false, Some(machine)));
        }
        let piece = step(StoreStep::Read {
            offset,
            len: CHUNK,
            staged: true,
        })?;
        let Some(SdkValue::Bytes(bytes)) = piece.get("bytes") else {
            return Ok(());
        };
        std::io::Write::write_all(&mut out, bytes).map_err(failed)?;
        offset += bytes.len() as u64;
        sent(offset);
        stage!("backup.create", "DuringSend", stop.requested());
        if stop.requested() {
            return Err(stopped(Some("send"), false, Some(machine)));
        }
        if (bytes.len() as u64) < CHUNK {
            return Ok(());
        }
    }
}

/// The answer of a create that sends nothing (#1240), or `None` to send as
/// before: the link of `bucket` names `file` and records its copy's sha256
/// and heads, no create began sending another copy, the Store's heads are
/// still the link's (history and the paths its projects hide, the rule a
/// restore's `replaceable` applies), and the bucket holds that copy,
/// written by this home. The heads are read first, so a changed Store costs
/// no request here; a heads read that fails sends as before.
fn unchanged(
    home: &Path,
    record: &StoreRecord,
    (bucket, file, object): (&str, &str, &str),
    driver: &dyn Driver,
    home_id: &str,
    executor: &mut Executor,
) -> Result<Option<SdkValue>> {
    let Some(link) = record.link(bucket).filter(|link| link.file() == Some(file)) else {
        return Ok(None);
    };
    let (Some(sha256), Some(heads)) = (link.sha256(), link.heads()) else {
        return Ok(None);
    };
    // Only this link's unfinished or failed transfer warrants a retry.
    if link.to_record().get(SENDING).is_some() || heads.is_empty() || link.failed() {
        return Ok(None);
    }
    match super::list::heads_on(home, record.name(), executor) {
        Ok(now) if now == heads => {}
        _ => return Ok(None),
    }
    let Some(found) = driver.stat(object).map_err(remote_error)? else {
        return Ok(None);
    };
    let Some(binding) = record.binding() else {
        return Ok(None);
    };
    let Some(copy) = observed(&found, home_id, binding, driver.limits().max_file) else {
        return Ok(None);
    };
    if copy.sha256 != sha256 || hex(&copy.heads) != heads || link.bytes() != Some(copy.bytes) {
        return Ok(None);
    }
    let size = copy.bytes;
    Ok(Some(SdkValue::map([
        ("file", SdkValue::text(file)),
        ("size", SdkValue::Int(size as i64)),
        ("unchanged", SdkValue::Bool(true)),
        ("outcome", SdkValue::text("unchanged")),
        ("store", SdkValue::text(record.name())),
        ("bucket", SdkValue::text(bucket)),
        ("object", SdkValue::text(object)),
        ("sha256", hex_text(&sha256)),
        ("heads_sha256", SdkValue::text(&heads)),
    ])))
}

/// One HEAD can identify an object, but cannot verify its contents.
struct Observed {
    bytes: u64,
    sha256: [u8; 32],
    heads: [u8; 32],
}

fn observed(found: &Stat, home_id: &str, binding: &[u8], max_file: u64) -> Option<Observed> {
    let meta = &found.metadata;
    let (writer, machine) = meta.get(EXPORTED_FROM)?.split_once('/')?;
    if writer != home_id
        || machine.is_empty()
        || binding.is_empty()
        || meta.get(remote::object::BINDING)? != &hex(binding)
    {
        return None;
    }
    let bytes = meta.get(pieces::BYTES)?.parse::<u64>().ok()?;
    if bytes == 0 || bytes > i64::MAX as u64 {
        return None;
    }
    match meta.get(pieces::LAYOUT)?.as_str() {
        pieces::WHOLE if found.bytes == bytes && bytes <= max_file => {}
        // The object's physical length is the manifest's, not the Store's.
        pieces::PIECES if bytes > max_file && (1..=pieces::MAX_MANIFEST).contains(&found.bytes) => {
        }
        _ => return None,
    }
    Some(Observed {
        bytes,
        sha256: pieces::parse_hex32(meta.get(pieces::SHA256)?)?,
        heads: pieces::parse_hex32(meta.get(remote::HEADS)?)?,
    })
}

/// The bucket holds what this home expects at `object`, and no other home
/// wrote it (`Exists` when its `layerfs-exported-from` names another home).
fn check(
    driver: &dyn Driver,
    object: &str,
    file: &str,
    expected: Expected,
    home_id: &str,
    binding: &[u8],
) -> Result<Option<StoreLink>> {
    let found = driver.stat(object).map_err(remote_error)?;
    if let Some(from) = found.as_ref().and_then(|m| m.metadata.get(EXPORTED_FROM)) {
        if from.split_once('/').map_or(from.as_str(), |(id, _)| id) != home_id {
            return Err(refused(
                "Exists",
                format!(
                    "the bucket's {object} was written by another home ({from}); back up to another file"
                ),
            ));
        }
    }
    match found {
        None if expected.last == remote::Expected::Absent => return Ok(None),
        Some(stat) => {
            // Older copies can lack heads or logical length. Their known
            // digest still permits a fresh backup, never an unchanged answer.
            let digest = stat
                .metadata
                .get(pieces::SHA256)
                .and_then(|v| pieces::parse_hex32(v));
            if let Some(digest) = digest.filter(|_| {
                stat.metadata
                    .get(remote::object::BINDING)
                    .is_none_or(|v| v == &hex(binding))
            }) {
                if matches!(expected.last, remote::Expected::Sha256(last) if digest == last) {
                    return Ok(None);
                }
                if expected.sending == Some(digest) {
                    // Apply the same replacement rule as for last. Only
                    // complete evidence carries size and heads forward.
                    let copy = observed(&stat, home_id, binding, driver.limits().max_file);
                    return Ok(Some(StoreLink::transfer(
                        file,
                        "create",
                        copy.as_ref().map(|c| c.bytes),
                        &digest,
                        copy.as_ref().map(|c| &c.heads),
                        stat.modified.and_then(|t| i64::try_from(t).ok()),
                    )));
                }
            }
        }
        _ => {}
    }
    Err(refused(
        "Conflict",
        format!("the bucket's {object} is not the copy this home last moved; nothing was uploaded"),
    ))
}
