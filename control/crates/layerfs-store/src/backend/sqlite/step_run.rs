//! A sqlite Store's file on the machine that holds it (H §7.3): the steps a
//! `store move`, a `store remove` and a `store create --machine` take on each side
//! (and, on a worker, the project entries a move writes beside the file). They run in the
//! caller's process for a machine whose calls run there (under the home) and in a machine's worker
//! for every other machine (under the worker's root). Paths come from the
//! root and the Store's name only, never from the caller. The steps that
//! read, replace or delete the file close this process's open copy first
//! (a worker keeps a Store open after its calls); a call running on it is
//! `InUse`.
use super::copy::{self, fingerprint, require};
use super::step_request::{StepFrame, StoreStep};
use crate::admin::open::lease::{self, Access};
use crate::admin::status::get::hex_text;
use crate::backend::drain;
use crate::backup::bucket::pieces;
use crate::backup::copy::heads::{heads, heads_under};
use layerfs_home::disk::paths;
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_home::reply::outcome::{failed, refused, stopped, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The largest piece one `read` returns.
pub const CHUNK: u64 = 8 << 20;

pub(super) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

// Publish a new transfer name only after its proof is in the step lock.
// An interrupted unnamed write vanishes on close. Never replace an
// existing path or overwrite the proof of an existing transfer.
#[cfg(target_os = "linux")]
fn first_piece(
    file: &Path,
    incoming: &Path,
    owner: &str,
    lock: &EntityLock,
    bytes: &[u8],
) -> Result<Option<std::fs::File>, SdkRefusal> {
    use nix::fcntl::{AtFlags, AT_FDCWD};
    use std::os::fd::AsRawFd;

    let mut handle = match std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_TMPFILE | libc::O_NOFOLLOW)
        .mode(0o600)
        .open(file.parent().unwrap())
    {
        Ok(handle) => handle,
        Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EISDIR)) => {
            return Ok(None);
        }
        Err(e) => return Err(failed(e)),
    };
    let fd = format!("/proc/self/fd/{}", handle.as_raw_fd());
    let meta = handle.metadata().map_err(failed)?;
    if !meta.created().is_ok_and(|t| t >= std::time::UNIX_EPOCH)
        || !Path::new(&fd).try_exists().map_err(failed)?
    {
        return Ok(None);
    }
    if copy::exists(incoming)? {
        return Err(refused("Exists", "a staged copy already exists"));
    }
    handle.write_all(bytes).map_err(failed)?;
    lock.remember(&copy::incoming(file, owner, meta)?)?;
    nix::unistd::linkat(
        AT_FDCWD,
        fd.as_str(),
        AT_FDCWD,
        incoming,
        AtFlags::AT_SYMLINK_FOLLOW,
    )
    .map_err(|e| create_error(e.into()))?;
    Ok(Some(handle))
}

fn create_error(error: std::io::Error) -> SdkRefusal {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        refused("Exists", "a staged copy already exists")
    } else {
        failed(error)
    }
}

fn length(path: &Path) -> Result<u64, SdkRefusal> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(failed(e)),
    }
}

/// The bytes free to this process on the filesystem that holds `path`,
/// or would: its nearest existing ancestor.
fn free(path: &Path) -> Result<u64, SdkRefusal> {
    let at = path.ancestors().find(|at| at.exists()).unwrap_or(path);
    let filesystem = nix::sys::statvfs::statvfs(at).map_err(failed)?;
    let free = u128::from(filesystem.blocks_available()) * u128::from(filesystem.fragment_size());
    Ok(u64::try_from(free).unwrap_or(u64::MAX))
}

/// `{ bytes, sha256, heads }` of the closed Store file at `file`.
fn digest(
    file: &Path,
    phase: &str,
    stop: Option<&AtomicBool>,
    progress: Option<&mut dyn FnMut(u64, u64)>,
    store_x: Option<&Arc<layerfs_persistence::Lifetime>>,
) -> Outcome {
    let (bytes, sha256) = match progress {
        Some(emit) => pieces::sha256_file_observed_stoppable(file, stop, emit),
        None => pieces::sha256_file_stoppable(file, None, stop),
    }
    .map_err(|why| {
        if matches!(why, crate::backup::bucket::error::RemoteError::Stopped) {
            stopped(Some(phase), false, None)
        } else {
            refused("Failed", why.to_string())
        }
    })?;
    if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
        return Err(stopped(Some(phase), false, None));
    }
    let res = store_x.map_or_else(|| heads(file), |x| heads_under(file, x));
    let heads = res.map_err(|why| refused("Failed", why))?;
    Ok(SdkValue::map([
        ("bytes", SdkValue::Int(bytes as i64)),
        ("sha256", hex_text(&sha256)),
        ("heads", hex_text(&heads)),
    ]))
}

/// Checkpoints and closes a leftover `-wal` beside `file` (a crashed opener's,
/// or one whose close could not wait for the writer lane),
/// through the same `seal` a graceful close takes (#86): a Store whose last
/// opener was killed keeps its committed frames in the log, which blocks a
/// snapshot until one opener folds them in. Nothing runs while no live
/// process holds the Store (the caller holds the exclusive intent and
/// lease), so this opens it once here and seals it.
fn checkpoint_leftover_wal(
    file: &Path,
    frame: &StepFrame,
    store_x: Option<&Arc<layerfs_persistence::Lifetime>>,
) -> Result<(), SdkRefusal> {
    if length(&with_suffix(file, "-wal"))? == 0 {
        return Ok(());
    }
    let Some(record) = &frame.store_record else {
        return Ok(());
    };
    let identity = crate::admin::record::identity::identity_of(record)?;
    let config = layerfs_persistence::PersistenceConfig::sqlite(file)
        .with_sqlite_profile(layerfs_persistence::SqlitePersistenceProfile::Normal);
    if let Ok(handles) = layerfs_persistence::SqliteHandles::open_borrowed(
        config,
        &identity.binding,
        identity.cursor_key,
        true,
        false,
        store_x.cloned(),
    ) {
        // a failure leaves the log for the caller's own message: no retry
        let _ = handles.seal();
    }
    Ok(())
}

/// Runs `frame`'s step on its Store under `root` (the home, or a worker's
/// root).
pub fn run(root: &Path, frame: &StepFrame) -> Outcome {
    run_observed(root, frame, &mut |_, _| {})
}

/// [`run`], reporting `(done, total)` bytes while hashing a `snapshot` or a
/// `verify` (#536 §10b).
pub fn run_observed(root: &Path, frame: &StepFrame, progress: &mut dyn FnMut(u64, u64)) -> Outcome {
    run_observed_stoppable(root, frame, None, progress)
}

/// [`run_observed`], checking `stop` between hashing chunks.
pub fn run_observed_stoppable(
    root: &Path,
    frame: &StepFrame,
    stop: Option<&AtomicBool>,
    progress: &mut dyn FnMut(u64, u64),
) -> Outcome {
    let store = frame.store.as_str();
    layerfs_home::names::StoreName::parse(store)?;
    let _step_lock = step_wait(&frame.step)
        .map(|wait| take_step_lock(root, store, wait))
        .transpose()?;
    let file = paths::store_file(root, store);
    let incoming = with_suffix(&file, ".incoming");
    // a compaction running here (its caller's lease may be gone after a
    // lost reply) keeps the file from being copied, replaced or deleted
    if matches!(
        frame.step,
        StoreStep::Snapshot
            | StoreStep::Stage
            | StoreStep::Install
            | StoreStep::Retire
            | StoreStep::PrepareRemove
            | StoreStep::Remove
    ) {
        crate::admin::maintenance::compact::refuse_while_running(&file, store)?;
    }
    // An unstaged `read` opens the Store file itself: closing that
    // descriptor would cancel every POSIX lock this process's SQLite holds
    // on it, so an open copy (a call may have reopened it since the
    // snapshot) is closed first, as for the steps that replace the file
    // (#776 S7).
    let _users = if matches!(
        frame.step,
        StoreStep::Snapshot
            | StoreStep::Install
            | StoreStep::Retire
            | StoreStep::PrepareRemove
            | StoreStep::Remove
            | StoreStep::Read { staged: false, .. }
    ) {
        crate::admin::open::close::close(&file)?;
        let access = match frame.step {
            StoreStep::Read { .. } => Access::Piece,
            _ => Access::File,
        };
        Some(lease::exclusive(root, store, access)?)
    } else {
        None
    };
    // Store X after cache close and users gate, held through the last proof
    // and effect (Remove takes its removal X in its arm). Retire and
    // PrepareRemove legitimately find their directory already gone on a
    // retry, where no lock side file is created. Close-only drop touches
    // no path after `rmdir`. Declared after `_users` so it drops first.
    let dir = paths::store_dir(root, store);
    let real_dir =
        std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
    let needs_x = match frame.step {
        StoreStep::Snapshot | StoreStep::Install | StoreStep::Read { staged: false, .. } => true,
        StoreStep::Retire | StoreStep::PrepareRemove => real_dir,
        _ => false,
    };
    let _store_x = needs_x.then(|| drain::store_x_guard(&file)).transpose()?;
    if matches!(frame.step, StoreStep::Install) {
        layerfs_persistence::Lifetime::reclaim_scoped(&file).map_err(drain::lock_refusal)?;
    }
    let locked = || &_step_lock.as_ref().expect("copy step lock").1;
    match &frame.step {
        // whether the file is here, its size with its write-ahead log and
        // any partial incoming copy, and the free bytes where it is (or
        // would be)
        StoreStep::Stat => {
            let partial = match std::fs::symlink_metadata(&incoming) {
                Ok(meta) => Some(meta.len()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(failed(e)),
            };
            Ok(SdkValue::map([
                ("exists", SdkValue::Bool(file.is_file())),
                ("guarded_copy", SdkValue::Bool(true)),
                (
                    "free",
                    SdkValue::Int(free(&file)?.min(i64::MAX as u64) as i64),
                ),
                ("bytes", SdkValue::Int(length(&file)? as i64)),
                (
                    "wal_bytes",
                    SdkValue::Int(length(&with_suffix(&file, "-wal"))? as i64),
                ),
                ("incoming", SdkValue::Bool(partial.is_some())),
                ("incoming_bytes", SdkValue::Int(partial.unwrap_or(0) as i64)),
            ]))
        }
        // an empty Store at the file's place, by the identity the caller's
        // record holds; nothing is left when it cannot be made, and a
        // folder another caller made is never this step's to remove
        StoreStep::Create => {
            let record = frame
                .store_record
                .as_ref()
                .ok_or_else(|| refused("InvalidInput", "a Store create carries its record"))?;
            let identity = crate::admin::record::identity::identity_of(record)?;
            let directory = paths::store_dir(root, store);
            if let Some(parent) = directory.parent() {
                layerfs_home::disk::private_dir(parent)?;
            }
            let policy = layerfs_storage::StoragePolicy::frozen_default();
            let (created, made) =
                crate::admin::record::identity::make_empty(&directory, &file, &identity, policy);
            match created {
                Ok(sealed) => Ok(SdkValue::map([(
                    "sqlite",
                    SdkValue::text(sealed.sqlite_version),
                )])),
                Err(refusal) => {
                    if made == crate::admin::record::identity::MadeDirectory::ThisCall {
                        let _ = std::fs::remove_dir_all(&directory);
                    }
                    Err(refusal)
                }
            }
        }
        // the heads of the file as it is: a read of its pages, no Store
        // opened and nothing written; null when there is no file
        StoreStep::Heads => Ok(SdkValue::map([(
            "heads",
            match file.is_file() {
                true => {
                    let _guard = crate::admin::open::lease::probe(root, store)?;
                    hex_text(&heads(&file).map_err(|why| refused("Failed", why))?)
                }
                false => SdkValue::Null,
            },
        )])),
        // the compaction record beside the Store only: a live read shows
        // its op and phase without opening the Store database or an artifact
        StoreStep::CompactOp => crate::admin::maintenance::compact::recorded_run(&file),
        // snapshot: the idle Store's bytes, sha256 and history heads. A Store
        // nobody holds has no write-ahead log left unless a process crashed;
        // if a crashed opener left one, checkpoint and close it first.
        StoreStep::Snapshot => {
            if !file.is_file() {
                return Err(refused(
                    "NotFound",
                    format!("no Store file {}", file.display()),
                ));
            }
            let owner = frame.owner()?;
            if copy::exists(&incoming)? {
                return Err(refused("Conflict", "staging beside the source Store"));
            }
            checkpoint_leftover_wal(&file, frame, _store_x.as_ref())?;
            if length(&with_suffix(&file, "-wal"))? > 0 {
                return Err(refused(
                    "Failed",
                    format!(
                        "{} has an unfinished write-ahead log; open the Store once on its machine",
                        file.display()
                    ),
                ));
            }
            copy::binding(&file, frame, _store_x.as_ref())?;
            let proof = fingerprint(&file, owner, "snapshot")?;
            let result = digest(&file, "snapshot", stop, Some(progress), _store_x.as_ref())?;
            // Reading heads can update shared memory. Require the same
            // database and an empty WAL, then bind the final sidecars.
            if proof != fingerprint(&file, owner, "snapshot")?
                || length(&with_suffix(&file, "-wal"))? > 0
            {
                return Err(refused("Conflict", "Store changed during snapshot"));
            }
            locked().remember(&fingerprint(&file, owner, "copy")?)?;
            Ok(result)
        }
        // a consistent snapshot of the live Store for a backup, staged
        // beside it; `{ bytes, sha256, heads, sqlite }`
        StoreStep::Stage => {
            let staged = with_suffix(&file, ".backup");
            let _ = std::fs::remove_file(&staged);
            let open = crate::admin::open::args::OpenArgs::in_root(
                root,
                store,
                frame.store_record.clone(),
            );
            let sealed = crate::admin::open::service::with_service(&open, |service| {
                service
                    .opened
                    .file()
                    .ok_or_else(|| {
                        refused(
                            "Failed",
                            format!(
                                "snapshot: {}",
                                crate::words::persistence(
                                    &layerfs_storage::port::PersistenceError::BackendUnavailable
                                )
                            ),
                        )
                    })?
                    .snapshot(&staged, &mut |_, _| {})
                    .map_err(|e| {
                        refused(
                            "Failed",
                            format!("snapshot: {}", crate::words::persistence(&e)),
                        )
                    })
            })?;
            let digest = digest(&staged, "snapshot", stop, None, None)?;
            Ok(layerfs_home::disk::with_field(
                digest,
                "sqlite",
                SdkValue::text(sealed.sqlite_version),
            ))
        }
        StoreStep::Unstage => {
            // `removed`: whether a staged snapshot was there
            let removed = match std::fs::remove_file(with_suffix(&file, ".backup")) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(failed(e)),
                Err(_) => false,
                Ok(()) => true,
            };
            Ok(SdkValue::map([
                ("unstaged", SdkValue::Bool(true)),
                ("removed", SdkValue::Bool(removed)),
            ]))
        }
        StoreStep::Read {
            offset,
            len,
            staged,
        } => {
            let (offset, len) = (*offset, (*len).min(CHUNK));
            let source = if *staged {
                with_suffix(&file, ".backup")
            } else {
                file.clone()
            };
            if !staged {
                require(locked(), &fingerprint(&file, frame.owner()?, "copy")?)?;
            }
            let mut handle = std::fs::File::open(&source).map_err(failed)?;
            handle.seek(SeekFrom::Start(offset)).map_err(failed)?;
            let mut bytes = Vec::with_capacity(len as usize);
            handle.take(len).read_to_end(&mut bytes).map_err(failed)?;
            Ok(SdkValue::map([("bytes", SdkValue::Bytes(bytes))]))
        }
        // send: the transfer's own staging file, written in order; offset 0
        // creates a new file and cannot truncate another operation
        StoreStep::Write { offset, bytes } => {
            let offset = *offset;
            if file.exists() {
                return Err(refused(
                    "Exists",
                    format!("a Store file is already at {}", file.display()),
                ));
            }
            let owner = frame.owner()?;
            if file.parent().unwrap().is_symlink() {
                return Err(refused("Conflict", "linked Store directory"));
            }
            let acknowledge = |handle| {
                crate::admin::stage::close_piece(handle).map_err(failed)?;
                Ok(SdkValue::map([(
                    "bytes",
                    SdkValue::Int((offset + bytes.len() as u64) as i64),
                )]))
            };
            let previous = if offset == 0 {
                layerfs_home::disk::private_dir(&paths::store_dir(root, store))?;
                #[cfg(target_os = "linux")]
                if let Some(handle) = first_piece(&file, &incoming, owner, locked(), bytes)? {
                    return acknowledge(handle);
                }
                None
            } else {
                let proof = fingerprint(&file, owner, "incoming")?;
                require(locked(), &proof)?;
                Some(proof)
            };
            let mut handle = std::fs::OpenOptions::new()
                .write(true)
                .create_new(offset == 0)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .mode(0o600)
                .open(&incoming)
                .map_err(create_error)?;
            let meta = handle.metadata().map_err(failed)?;
            if meta.len() != offset {
                return Err(refused(
                    "Failed",
                    "the staged copy is not the length this piece follows",
                ));
            }
            // Prove the descriptor we append to. A replacement at the path
            // during write must never acquire this operation's proof.
            let stable = meta.created().is_ok_and(|t| t >= std::time::UNIX_EPOCH);
            let proof = copy::incoming(&file, owner, meta)?;
            if let Some(previous) = previous {
                if previous != proof {
                    return Err(refused("Conflict", "staging changed while opening"));
                }
                handle.seek(SeekFrom::Start(offset)).map_err(failed)?;
            } else if stable {
                locked().remember(&proof)?;
            }
            let written = handle.write_all(bytes);
            if !stable {
                let meta = handle.metadata().map_err(failed)?;
                locked().remember(&copy::incoming(&file, owner, meta)?)?;
            }
            written.map_err(failed)?;
            // File::drop discards errors reported by close. Never acknowledge
            // such a piece or retry a close against a possibly reused fd.
            acknowledge(handle)
        }
        // verify: the staged copy's sha256 and heads are the snapshot's
        StoreStep::Verify {
            bytes,
            sha256,
            heads,
        } => {
            let owner = frame.owner()?;
            let proof = fingerprint(&file, owner, "incoming")?;
            require(locked(), &proof)?;
            let verified = fingerprint(&file, owner, "verified")?;
            let got = digest(&incoming, "verify", stop, Some(progress), None)?;
            let text = |t: &Option<String>| t.as_deref().map(SdkValue::text);
            let expected = [
                ("bytes", bytes.map(SdkValue::Int)),
                ("sha256", text(sha256)),
                ("heads", text(heads)),
            ];
            for (field, want) in expected {
                if got.get(field) != Some(&want.unwrap_or_default()) {
                    return Err(refused(
                        "Failed",
                        format!("the copied Store's {field} is not the snapshot's; the copy is kept at {}", incoming.display()),
                    ));
                }
            }
            let renamed = copy::installation(
                &incoming,
                owner,
                got.get_text("sha256")
                    .ok_or_else(|| refused("Failed", "missing verified digest"))?,
            )?;
            if verified != fingerprint(&file, owner, "verified")? {
                return Err(refused("Conflict", "staging changed during verification"));
            }
            locked().prepare_change(&verified)?;
            crate::admin::stage::stage!("store.move", "ProofPrepared", false);
            locked().finish_change(&verified)?;
            locked().prepare_change(&renamed)?;
            Ok(got)
        }
        // install: rename the verified copy into place, never over a Store
        StoreStep::Install => {
            if file.exists() {
                return Err(refused(
                    "Exists",
                    format!("a Store file is already at {}", file.display()),
                ));
            }
            let owner = frame.owner()?;
            require(locked(), &fingerprint(&file, owner, "verified")?)?;
            copy::bare(&file)?;
            #[cfg(target_os = "linux")]
            nix::fcntl::renameat2(
                nix::fcntl::AT_FDCWD,
                &incoming,
                nix::fcntl::AT_FDCWD,
                &file,
                nix::fcntl::RenameFlags::RENAME_NOREPLACE,
            )
            .map_err(failed)?;
            #[cfg(not(target_os = "linux"))]
            std::fs::rename(&incoming, &file).map_err(failed)?;
            crate::admin::stage::stage!("store.move", "CopyRenamed", false);
            fingerprint(&file, owner, "copy")
                .and_then(|proof| locked().finish_change(&proof))
                .map_err(|r| refused("Unknown", r.message))?;
            Ok(SdkValue::map([(
                "installed",
                SdkValue::text(file.display().to_string()),
            )]))
        }
        // retire: a copy the record does not name (the source's, after the
        // record names the target, or what an ended transfer left), with
        // any partial copy; the Store's folder and records stay
        StoreStep::PrepareRemove => {
            let owner = frame.owner()?;
            if copy::exists(&file)? {
                if copy::exists(&incoming)? {
                    return Err(refused("Conflict", "unexpected staged copy"));
                }
                copy::binding(&file, frame, _store_x.as_ref())?;
                locked().remember(&fingerprint(&file, owner, "copy")?)?;
            }
            Ok(SdkValue::Null)
        }
        StoreStep::Retire => {
            copy::check_delete(&file, locked(), frame.owner()?)?;
            if copy::exists(&file)? {
                copy::remove_sidecars(&file, locked(), frame.owner()?)?;
                std::fs::remove_file(&file).map_err(failed)?;
            } else if copy::exists(&incoming)? {
                std::fs::remove_file(&incoming).map_err(failed)?;
            }
            Ok(SdkValue::map([("retired", SdkValue::Bool(true))]))
        }
        // remove: the Store's whole directory on this machine (a worker's
        // root: `store.remove`, and the retire of a push's or pull's source
        // there). A recordless real directory loses only `.incoming` and
        // `.lock` side files before a strict `rmdir` (`ENOTEMPTY` on foreign
        // entries). Symlinks are never followed.
        StoreStep::Remove => {
            let existed = copy::exists(&dir)?;
            let _remove_x = real_dir
                .then(|| drain::removal_x_guard(&file))
                .transpose()?;
            copy::check_delete(&file, locked(), frame.owner()?)?;
            if real_dir && copy::exists(&file)? {
                copy::remove_sidecars(&file, locked(), frame.owner()?)?;
                drain::empty_record_last(&dir, &file).map_err(failed)?;
            } else if existed {
                if real_dir {
                    drain::remove_one(&incoming).map_err(failed)?;
                    drain::remove_locks_and_rmdir(&dir).map_err(failed)?;
                } else {
                    std::fs::remove_dir(&dir).map_err(failed)?;
                }
            }
            if let Some((path, lock)) = _step_lock {
                lock.remove(&path)?;
            }
            Ok(SdkValue::map([("removed", SdkValue::Bool(existed))]))
        }
        // entries: the project entries kept beside the Store, rebuilt from
        // the file installed here; missing or incomplete ones only
        StoreStep::Entries => {
            let record = frame.store_record.as_ref().ok_or_else(|| {
                refused("InvalidInput", "a Store entries step carries its record")
            })?;
            let entries = || {
                crate::data::project::record::restored::write_entries(root, store, record, &file)
            };
            let Some(owner) = record.get_text("placement") else {
                return entries();
            };
            let check = || require(locked(), &fingerprint(&file, owner, "copy")?);
            check()?;
            let answer = entries().unwrap_or_else(|error| {
                SdkValue::map([("repair_error", SdkValue::text(error.message))])
            });
            check()?;
            Ok(layerfs_home::disk::with_field(
                answer,
                "installed_by",
                SdkValue::text(owner),
            ))
        }
    }
}

fn step_wait(step: &StoreStep) -> Option<Duration> {
    match step {
        StoreStep::Stat | StoreStep::Heads | StoreStep::CompactOp => None,
        StoreStep::Read { staged: true, .. } => None,
        // An unstaged read closes a raw descriptor on the live SQLite file.
        StoreStep::Read { staged: false, .. } | StoreStep::Create | StoreStep::Snapshot => {
            Some(Duration::ZERO)
        }
        StoreStep::Stage
        | StoreStep::Unstage
        | StoreStep::Write { .. }
        | StoreStep::Verify { .. }
        | StoreStep::Install
        | StoreStep::Retire
        | StoreStep::PrepareRemove
        | StoreStep::Remove
        | StoreStep::Entries => Some(entity::WAIT),
    }
}

pub(crate) fn take_step_lock(
    root: &Path,
    store: &str,
    wait: Duration,
) -> Result<(PathBuf, EntityLock), SdkRefusal> {
    let path = paths::store_steps_lock(root, store);
    if let Some(parent) = path.parent() {
        layerfs_home::disk::private_dir(parent)?;
    }
    let held = format!("another Store {store} step held its lock");
    if let Some(lock) = entity::try_current(&path, true)? {
        return Ok((path, lock));
    }
    if wait.is_zero() {
        return Err(refused("Busy", format!("Store {store} has a running step")));
    }
    // Never queue behind a worker converting or replacing this Store.
    // A step-only holder can still finish its bounded transfer handoff.
    drop(crate::admin::open::lease::probe(root, store)?);
    let lock = entity::take_current(&path, wait, &held)?;
    Ok((path, lock))
}

/// A partial local copy can coexist with an unrelated database. Check and
/// discard only staging. A legacy name alone never authorizes a delete.
pub(crate) fn discard_partial(home: &Path, store: &str, owner: &str) -> Result<(), SdkRefusal> {
    let (_, lock) = take_step_lock(home, store, entity::WAIT)?;
    let file = paths::store_file(home, store);
    let incoming = with_suffix(&file, ".incoming");
    if copy::exists(&incoming)? {
        copy::check_partial(&file, &lock, owner)?;
        std::fs::remove_file(&incoming).map_err(failed)?;
    }
    Ok(())
}
