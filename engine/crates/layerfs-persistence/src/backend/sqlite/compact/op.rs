//! The `<store>.compact-op` sidecar record, its artifact paths and the crash failpoints.

use super::types::{db_error, io_error, MarkTuple, ARTIFACT_SUFFIXES, OP_SUFFIX};
use crate::gc::compact::{CompactFailpoint, CompactKeptWaste, CompactRequest, OwnerLiveness};
use layerfs_history::error::{HistoryError, HistoryResult};
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The §11 totals a rebuild recorded once it built the installed Store, so a
/// later call that adopts an installed `G + 1` leftover answers the original
/// outcome instead of re-running the decision on the already rebuilt Store.
#[derive(Clone, Debug)]
pub(crate) struct InstalledReport {
    pub(crate) dead_bytes: u64,
    pub(crate) logical_discarded: u64,
    pub(crate) backend_reusable: u64,
    pub(crate) physical_shrink: u64,
    pub(crate) kept_waste: CompactKeptWaste,
    pub(crate) peak_temp: u64,
    pub(crate) total_stored: u64,
}

impl InstalledReport {
    /// The record's `installed_*` block; appended after the base fields so a
    /// record written before these existed still reads as uninstalled data.
    fn encode(&self) -> String {
        let references = self
            .kept_waste
            .delta_base_references
            .iter()
            .map(|reference| hex(reference))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "installed=1\ninstalled_dead={}\ninstalled_logical={}\n\
             installed_reusable={}\ninstalled_shrink={}\ninstalled_peak_temp={}\n\
             installed_total={}\ninstalled_kept_dead={}\ninstalled_kept_delta={}\n\
             installed_kept_inode={}\ninstalled_kept_capped={}\ninstalled_kept_refs={}\n",
            self.dead_bytes,
            self.logical_discarded,
            self.backend_reusable,
            self.physical_shrink,
            self.peak_temp,
            self.total_stored,
            self.kept_waste.dead_in_retained_packs_bytes,
            self.kept_waste.delta_bases_bytes,
            self.kept_waste.inode_blocks_bytes,
            u8::from(self.kept_waste.delta_base_references_capped),
            references,
        )
    }

    /// Reads the `installed_*` block; `None` when it is absent or unreadable,
    /// so a record written before it keeps the pre-install resume path.
    fn read(values: &BTreeMap<&str, &str>) -> Option<Self> {
        if values.get("installed") != Some(&"1") {
            return None;
        }
        let number = |key: &str| -> Option<u64> { values.get(key)?.parse().ok() };
        let references = values
            .get("installed_kept_refs")
            .filter(|text| !text.is_empty())
            .map(|text| {
                text.split(',')
                    .map(unhex::<32>)
                    .collect::<Option<Vec<[u8; 32]>>>()
            })
            .unwrap_or(Some(Vec::new()))?;
        Some(Self {
            dead_bytes: number("installed_dead")?,
            logical_discarded: number("installed_logical")?,
            backend_reusable: number("installed_reusable")?,
            physical_shrink: number("installed_shrink")?,
            kept_waste: CompactKeptWaste {
                dead_in_retained_packs_bytes: number("installed_kept_dead")?,
                delta_bases_bytes: number("installed_kept_delta")?,
                delta_base_references: references,
                delta_base_references_capped: values
                    .get("installed_kept_capped")
                    .is_some_and(|value| *value == "1"),
                inode_blocks_bytes: number("installed_kept_inode")?,
            },
            peak_temp: number("installed_peak_temp")?,
            total_stored: number("installed_total")?,
        })
    }
}

/// Keep the v1 fields older engines need to exclude a live worker and replay
/// an installed rebuild. Lock the staged inode *before* making it visible.
/// The first lock stays held until its replacement is visible and locked.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn write_marker(
    store: &Path,
    request: &CompactRequest,
    started: i64,
    tuple: &MarkTuple,
    digest: [u8; 32],
    report: Option<&InstalledReport>,
) -> HistoryResult<nix::fcntl::Flock<std::fs::File>> {
    use nix::fcntl::{Flock, FlockArg};
    use std::io::Write;
    let digest = hex(&digest);
    let mut text = format!(
        "version=1\nop_id={}\ngeneration={}\nphase=compact\nstarted_ms={started}\n\
owner_pid={}\nowner_pid_start={}\nowner_pid_boot={}\nowner_pid_namespace={}\n\
catalog_id={}\nnext_history_serial={}\nnext_pack_id={}\nnext_ordinal={}\n\
mark_serial={}\nmark_pack_id={}\nmark_digest={digest}\nmark_totals={},{},{},{}\n\
mark_stamp={}\nhistory_rows={}\nlive_heads_digest={digest}\n",
        hex(&request.op_id),
        tuple.generation,
        request
            .owner_pid
            .map_or_else(String::new, |p| p.to_string()),
        request
            .owner_pid_start
            .map_or_else(String::new, |s| s.to_string()),
        request
            .owner_pid_boot
            .map_or_else(String::new, |b| format!("{b:032x}")),
        crate::gc::admission::intents::current_namespace()
            .map_or_else(String::new, |n| n.to_string()),
        hex(&tuple.catalog_id),
        tuple.next_history_serial,
        tuple.next_pack_id,
        tuple.next_ordinal,
        tuple.next_history_serial.saturating_sub(1),
        tuple.next_pack_id,
        tuple.logical,
        tuple.canonical,
        tuple.stored,
        tuple.metadata,
        tuple.stamp,
        tuple.history_rows,
    );
    if let Some(report) = report {
        text.push_str(&report.encode());
    }
    let tmp = op_temporary_path(store);
    clear_temporary(&tmp)?;
    let mut file = reserve_new_file(&tmp)?;
    file.write_all(text.as_bytes()).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    let lock =
        Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| io_error(e.into()))?;
    std::fs::rename(tmp, op_path(store)).map_err(io_error)?;
    super::install::sync_directory(store)?;
    Ok(lock)
}

pub(crate) fn clear_temporary(tmp: &Path) -> HistoryResult<()> {
    match std::fs::symlink_metadata(tmp) {
        Ok(meta) if meta.is_file() => std::fs::remove_file(tmp).map_err(io_error),
        Ok(_) => Err(HistoryError::Integrity(
            "compaction temporary record is not a regular file",
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(e)),
    }
}

/// Recovery needs the identity and original receipt, never a saved step.
pub(crate) struct RunOp {
    pub(crate) status: CompactOpStatus,
    pub(crate) history_rows: u64,
    pub(crate) installed: Option<InstalledReport>,
    namespace: Option<u64>,
    pub(crate) catalog_id: Vec<u8>,
}

impl RunOp {
    pub(crate) fn read(store: &Path) -> Option<Self> {
        Self::read_checked(store).ok().flatten()
    }

    fn read_checked(store: &Path) -> std::io::Result<Option<Self>> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        }
        let mut file = match options.open(op_path(store)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        use std::io::Read;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Self::decode(file, &text)
            .map(Some)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))
    }

    fn decode(file: std::fs::File, text: &str) -> Option<Self> {
        let fields: BTreeMap<_, _> = text
            .lines()
            .map(|l| l.split_once('='))
            .collect::<Option<_>>()?;
        let get = |key: &str| fields.get(key).copied();
        if get("version")? != "1" {
            return None;
        }
        // Validate the legacy tuple even though it is never a resumption cursor.
        let catalog_id = unhex_vec(get("catalog_id")?)?;
        unhex::<32>(get("live_heads_digest")?)?;
        for key in [
            "next_history_serial",
            "next_pack_id",
            "next_ordinal",
            "mark_stamp",
        ] {
            get(key)?.parse::<i64>().ok()?;
        }
        let mut totals = get("mark_totals")?.split(',');
        for _ in 0..4 {
            totals.next()?.parse::<i64>().ok()?;
        }
        let phase = get("phase")?;
        let legacy = phase != "compact" || get("returned").is_some();
        let installed = InstalledReport::read(&fields);
        if !legacy
            && fields
                .keys()
                .any(|key| *key == "installed" || key.starts_with("installed_"))
            && (installed.is_none()
                || get("installed_kept_refs").is_none()
                || !matches!(get("installed_kept_capped"), Some("0" | "1")))
        {
            return None;
        }
        let returned = if legacy {
            get("returned") == Some("1")
        } else {
            // Probe the exact inode just decoded. Shared probes never block
            // each other. An inconclusive probe must not authorize adoption.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockSharedNonblock).is_ok()
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                false
            }
        };
        Some(Self {
            status: CompactOpStatus {
                op_id: unhex(get("op_id")?)?,
                generation: get("generation")?.parse().ok()?,
                phase: if phase == "compact" { "mark" } else { phase }.to_owned(),
                started_ms: get("started_ms")?.parse().ok()?,
                owner_pid: get("owner_pid").and_then(|v| v.parse().ok()),
                owner_pid_start: get("owner_pid_start").and_then(|v| v.parse().ok()),
                owner_pid_boot: get("owner_pid_boot")
                    .and_then(|v| u128::from_str_radix(v, 16).ok()),
                uncertain: true,
                returned,
                legacy,
            },
            namespace: get("owner_pid_namespace").and_then(|v| v.parse().ok()),
            catalog_id,
            history_rows: get("history_rows")?.parse().ok()?,
            installed,
        })
    }

    pub(crate) fn busy(&self, owner_live: Option<OwnerLiveness>) -> bool {
        let s = &self.status;
        !s.returned
            && (!s.legacy
                || owner_live.is_some_and(|live| {
                    live(
                        s.owner_pid,
                        s.owner_pid_start,
                        s.owner_pid_boot,
                        self.namespace,
                    )
                }))
    }
}

/// True when `<store>.compact-op` still names `op_id`.
pub(crate) fn op_record_names(store: &Path, op_id: &[u8; 16]) -> bool {
    RunOp::read(store).is_some_and(|recorded| recorded.status.op_id == *op_id)
}

/// Removes `<store>.compact-op` only while it still names `op_id`: a record
/// another run wrote is never deleted. A record that names `op_id` and cannot
/// be removed is the `Integrity` refusal a settle or abort reports.
pub(crate) fn remove_op_record(store: &Path, op_id: &[u8; 16]) -> HistoryResult<()> {
    if !op_record_names(store, op_id) {
        return Ok(());
    }
    let path = op_path(store);
    if std::fs::remove_file(&path).is_err() && std::fs::symlink_metadata(&path).is_ok() {
        return Err(HistoryError::Integrity("compaction record"));
    }
    Ok(())
}

/// The operation a Store's `<store>.compact-op` records, as `store.status`
/// (T10.1) projects it: the operation identity, the generation the run started
/// at, its phase, its owner and whether its outcome is known. A settled run
/// removes the record, so [`compact_op_status`] returns `None`.
#[doc(hidden)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactOpStatus {
    /// The 16-byte operation identity.
    pub op_id: [u8; 16],
    /// The generation the run started at.
    pub generation: i64,
    /// Coarse `mark` when the record holds `phase=compact` (an admitted run with
    /// no saved step); a legacy record's phase string verbatim otherwise.
    pub phase: String,
    /// When the run started, in Unix milliseconds.
    pub started_ms: i64,
    /// The owning process id, when the run recorded one.
    pub owner_pid: Option<u32>,
    /// The owner's kernel start time, when recorded.
    pub owner_pid_start: Option<u64>,
    /// The owner's kernel boot id, when recorded.
    pub owner_pid_boot: Option<u128>,
    /// True while the record remains: the run did not settle, so its outcome
    /// is unknown. `store.status` reports `busy` while an in-flight owner
    /// lives and `unresolved` for a returned run's leftover or a gone owner.
    pub uncertain: bool,
    /// For current records, true once the marker lock is free, including
    /// after process death. Older records supply the saved returned bit.
    pub returned: bool,
    // Only legacy markers require process evidence for liveness.
    legacy: bool,
}

impl CompactOpStatus {
    /// Project the marker lock for current runs and the caller's process
    /// evidence for legacy runs that did not lock the marker.
    #[must_use]
    pub fn status(&self, alive: bool) -> crate::gc::compact::CompactStatus {
        // A read in the admission window still projects a §11 phase: the run
        // is about to mark, and `admission` is not one of the four.
        let phase = if self.phase == "admission" {
            "mark".to_owned()
        } else {
            self.phase.clone()
        };
        crate::gc::compact::CompactStatus {
            id: format!("op-{}", hex(&self.op_id)),
            name: "store.compact",
            phase,
            started: self.started_ms,
            uncertain: self.uncertain,
            state: if !self.returned && (!self.legacy || alive) {
                "busy"
            } else {
                "unresolved"
            },
            phases: &crate::gc::compact::SQLITE_COMPACT_PHASES,
        }
    }
}

/// Reads the operation `<store>.compact-op` records, or `None` when the Store
/// has no compaction record. `store.status` (T10.1) uses this to show the
/// operation, its phase and its uncertain outcome; a settled run removes the
/// record (§9).
#[doc(hidden)]
#[must_use]
pub fn compact_op_status(store: &Path) -> Option<CompactOpStatus> {
    RunOp::read(store).map(|op| op.status)
}

/// Read the same marker as [`compact_op_status`] for recovery. Only a
/// missing file means absence. Unreadable evidence must not authorize cleanup.
#[doc(hidden)]
pub fn checked_compact_op_status(store: &Path) -> std::io::Result<Option<CompactOpStatus>> {
    Ok(RunOp::read_checked(store)?.map(|op| op.status))
}

pub(crate) use layerfs_os::clock::now_ms;

pub(crate) use layerfs_content::object::hex::hex;

pub(crate) use layerfs_content::object::hex::unhex as unhex_vec;

pub(crate) fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = unhex_vec(text)?;
    bytes.try_into().ok()
}

pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn op_path(store: &Path) -> PathBuf {
    with_suffix(store, OP_SUFFIX)
}

/// The incomplete op record an op write leaves when it dies before its rename.
pub(crate) fn op_temporary_path(store: &Path) -> PathBuf {
    with_suffix(&op_path(store), ".tmp")
}

/// The namespace belongs to one Store filename in this directory and one
/// catalog. Hash the raw name to keep path components short even on long or
/// non-UTF-8 Store names. Fixed-size catalog ids separate the two inputs.
fn scratch_prefix(store: &Path, catalog_id: &[u8]) -> String {
    let name = store.file_name().unwrap_or_default();
    let scope = blake3::Hasher::new()
        .update(catalog_id)
        .update(name.as_encoded_bytes())
        .finalize();
    format!(".lfs-rebuild-{}-", hex(&scope.as_bytes()[..16]))
}

fn scratch_name(rest: &str, only_op: Option<&str>) -> bool {
    let Some((op, rest)) = rest.split_once('-') else {
        return false;
    };
    let Some((nonce, tail)) = rest.split_once('.') else {
        return false;
    };
    let id = |s: &str| s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let side = tail
        .strip_prefix("db")
        .or_else(|| tail.strip_prefix("visited"));
    id(op)
        && id(nonce)
        && only_op.is_none_or(|want| want == op)
        && side
            .is_some_and(|s| matches!(s, "" | "-wal" | "-shm" | "-journal") || s.starts_with("-mj"))
}

/// One directory walk for legacy super-journals and this Store's scratch.
/// Fail before callers unlink anything if the inventory is incomplete.
pub(crate) fn artifact_paths(
    store: &Path,
    catalog_id: &[u8],
    only_op: Option<&[u8; 16]>,
) -> HistoryResult<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut legacy: Vec<_> = ARTIFACT_SUFFIXES
        .iter()
        .map(|suffix| with_suffix(store, suffix))
        .collect();
    let mj = with_suffix(store, ".compact-mj");
    let mj = mj.file_name().unwrap_or_default().as_encoded_bytes();
    let prefix = scratch_prefix(store, catalog_id);
    let op = only_op.map(|id| hex(id));
    let mut scratch = Vec::new();
    let parent = store
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for entry in std::fs::read_dir(parent).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(mj) {
            legacy.push(entry.path());
        } else if name
            .to_str()
            .and_then(|s| s.strip_prefix(&prefix))
            .is_some_and(|rest| scratch_name(rest, op.as_deref()))
        {
            scratch.push(entry.path());
        }
    }
    scratch.sort_unstable();
    Ok((legacy, scratch))
}

/// Keep both scratch files in the Store directory for the atomic rename.
pub(crate) fn scratch_paths(
    store: &Path,
    catalog_id: &[u8],
    op_id: &[u8; 16],
    nonce: &[u8; 16],
) -> (PathBuf, PathBuf) {
    let prefix = scratch_prefix(store, catalog_id);
    let stem = format!("{prefix}{}-{}", hex(op_id), hex(nonce));
    let path = store.with_file_name(stem);
    (path.with_extension("db"), path.with_extension("visited"))
}

pub(crate) fn sidecars(path: &Path) -> [PathBuf; 3] {
    ["-wal", "-shm", "-journal"].map(|suffix| with_suffix(path, suffix))
}

/// A collision never transfers ownership to the caller.
pub(crate) fn reserve_new_file(path: &Path) -> HistoryResult<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => HistoryError::Exists("staged compaction artifact"),
            _ => io_error(error),
        })
}

/// Opening SQLite with an existing sidecar could adopt unrelated content.
pub(crate) fn reserve_scratch(path: &Path) -> HistoryResult<std::fs::File> {
    for sidecar in sidecars(path) {
        match std::fs::symlink_metadata(sidecar) {
            Ok(_) => return Err(HistoryError::Exists("staged compaction artifact")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    reserve_new_file(path)
}

/// Open an already reserved scratch file without CREATE.
pub(crate) fn open_scratch(path: &Path) -> HistoryResult<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(db_error)?;
    connection
        .busy_timeout(std::time::Duration::ZERO)
        .map_err(db_error)?;
    Ok(connection)
}

/// Set by the real-process crash harness (T12.2's second arm): when present,
/// a reached failpoint connects to this Unix socket, writes one readiness
/// byte and blocks until the harness SIGKILLs the process. Production callers
/// never set it, so a failpoint keeps its in-process behaviour.
pub(crate) const CRASH_GATE_ENV: &str = "LAYERFS_COMPACT_CRASH_GATE";

/// Holds a reached failpoint until the test harness kills this process. The
/// variable being absent is a no-op: the in-process stop applies.
#[cfg(unix)]
pub(crate) fn crash_gate() -> HistoryResult<()> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let Some(path) = std::env::var_os(CRASH_GATE_ENV) else {
        return Ok(());
    };
    let mut gate = UnixStream::connect(path).map_err(io_error)?;
    gate.write_all(b"R").map_err(io_error)?;
    gate.flush().map_err(io_error)?;
    // The harness never releases the gate: it SIGKILLs this process here.
    let mut release = [0u8; 1];
    let _ = gate.read(&mut release);
    Ok(())
}

/// A test-only crash stop: leaves the state a crash would leave without
/// writing the marker again. `StopBeforeSeal` is no crash: at `BeforeSeal` it
/// sets the run's own stop flag and the run goes on to its cooperative stop.
pub(crate) fn stop_at(request: &CompactRequest, point: CompactFailpoint) -> HistoryResult<()> {
    if request.failpoint == Some(CompactFailpoint::StopBeforeSeal)
        && point == CompactFailpoint::BeforeSeal
    {
        if let Some(stop) = &request.stop {
            stop.store(true, std::sync::atomic::Ordering::Release);
        }
        return Ok(());
    }
    if request.failpoint != Some(point) {
        return Ok(());
    }
    #[cfg(unix)]
    crash_gate()?;
    Err(HistoryError::UnknownOutcome)
}
