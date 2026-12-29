//! The `<store>.compact-op` sidecar record, its artifact paths and the crash failpoints.

use super::types::db_error;
use super::types::io_error;
use super::types::MarkTuple;
use super::types::ARTIFACT_SUFFIXES;
use super::types::OP_SUFFIX;
use crate::gc::compact::CompactFailpoint;
use crate::gc::compact::CompactKeptWaste;
use crate::gc::compact::CompactRequest;
use crate::gc::compact::OwnerLiveness;
use layerfs_history::error::HistoryError;
use layerfs_history::error::HistoryResult;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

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

/// One recorded compaction run beside the Store.
#[derive(Clone, Debug)]
pub(crate) struct RunOp {
    pub(crate) op_id: [u8; 16],
    pub(crate) generation: i64,
    pub(crate) phase: String,
    pub(crate) started_ms: i64,
    pub(crate) owner_pid: Option<u32>,
    pub(crate) owner_pid_start: Option<u64>,
    pub(crate) owner_pid_boot: Option<u128>,
    /// The PID namespace the owner's id is meaningful in, when the kernel
    /// names one. A record written before this fact was kept leaves it unset
    /// and is matched by pid, start and boot alone.
    pub(crate) owner_pid_namespace: Option<u64>,
    pub(crate) tuple: MarkTuple,
    pub(crate) live_heads_digest: [u8; 32],
    /// True when the run that wrote this record has returned to its caller.
    /// Such a record is a leftover the next run judges, never an in-flight
    /// operation, even while the owner pid is still alive (§9).
    pub(crate) returned: bool,
    /// The §11 totals once the rebuild's target is built; `None` before any
    /// report value exists and in a record written before they were kept.
    pub(crate) installed: Option<InstalledReport>,
}

impl RunOp {
    pub(crate) fn encode(&self) -> String {
        let mut text = format!(
            "version=1\nop_id={}\ngeneration={}\nphase={}\nstarted_ms={}\n\
owner_pid={}\nowner_pid_start={}\nowner_pid_boot={}\nowner_pid_namespace={}\n\
catalog_id={}\nnext_history_serial={}\nnext_pack_id={}\nnext_ordinal={}\n\
mark_serial={}\nmark_pack_id={}\nmark_digest={}\nmark_totals={},{},{},{}\nmark_stamp={}\nhistory_rows={}\n\
live_heads_digest={}\nreturned={}\n",
            hex(&self.op_id),
            self.generation,
            self.phase,
            self.started_ms,
            self.owner_pid.map_or_else(String::new, |pid| pid.to_string()),
            self.owner_pid_start.map_or_else(String::new, |start| start.to_string()),
            self.owner_pid_boot.map_or_else(String::new, |boot| format!("{boot:032x}")),
            self.owner_pid_namespace.map_or_else(String::new, |namespace| namespace.to_string()),
            hex(&self.tuple.catalog_id),
            self.tuple.next_history_serial,
            self.tuple.next_pack_id,
            self.tuple.next_ordinal,
            self.tuple.next_history_serial.saturating_sub(1),
            self.tuple.next_pack_id,
            hex(&self.live_heads_digest),
            self.tuple.logical,
            self.tuple.canonical,
            self.tuple.stored,
            self.tuple.metadata,
            self.tuple.stamp,
            self.tuple.history_rows,
            hex(&self.live_heads_digest),
            u8::from(self.returned),
        );
        if let Some(installed) = &self.installed {
            text.push_str(&installed.encode());
        }
        text
    }

    /// Durably replaces `.compact-op` by rename: stage `.compact-op.tmp`
    /// without following a symlink, `sync_all` the staged file, rename, and
    /// `sync_all` the parent directory. A pre-existing non-regular
    /// `.compact-op.tmp` refuses `Integrity` untouched; a stale regular one is
    /// removed before `create_new`. Every sync failure is propagated so no
    /// caller replaces the live Store over a record whose durability is not
    /// established.
    pub(crate) fn write(&self, store: &Path) -> HistoryResult<()> {
        use std::io::Write as _;
        let path = op_path(store);
        let temporary = op_temporary_path(store);
        match std::fs::symlink_metadata(&temporary) {
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(HistoryError::Integrity(
                    "compaction temporary record is not a regular file",
                ));
            }
            Ok(_) => std::fs::remove_file(&temporary).map_err(io_error)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(io_error)?;
        file.write_all(self.encode().as_bytes()).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        drop(file);
        std::fs::rename(&temporary, &path).map_err(io_error)?;
        super::install::sync_directory(store)
    }

    pub(crate) fn read(store: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(op_path(store)).ok()?;
        let mut values = BTreeMap::new();
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            values.insert(key, value);
        }
        if values.get("version") != Some(&"1") {
            return None;
        }
        let op_id = unhex::<16>(values.get("op_id")?)?;
        let generation: i64 = values.get("generation")?.parse().ok()?;
        let phase = (*values.get("phase")?).to_owned();
        let started_ms: i64 = values.get("started_ms")?.parse().ok()?;
        let owner_pid = values
            .get("owner_pid")
            .filter(|text| !text.is_empty())
            .and_then(|text| text.parse().ok());
        let owner_pid_start = values
            .get("owner_pid_start")
            .filter(|text| !text.is_empty())
            .and_then(|text| text.parse().ok());
        let owner_pid_boot = values
            .get("owner_pid_boot")
            .filter(|text| !text.is_empty())
            .and_then(|text| u128::from_str_radix(text, 16).ok());
        // Optional: a record written before the namespace was kept leaves the
        // key out and is adopted by pid, start and boot alone, as it was then.
        let owner_pid_namespace = values
            .get("owner_pid_namespace")
            .filter(|text| !text.is_empty())
            .and_then(|text| text.parse().ok());
        let catalog_id = unhex_vec(values.get("catalog_id")?)?;
        let tuple = MarkTuple {
            catalog_id,
            generation,
            next_history_serial: values.get("next_history_serial")?.parse().ok()?,
            next_pack_id: values.get("next_pack_id")?.parse().ok()?,
            next_ordinal: values.get("next_ordinal")?.parse().ok()?,
            logical: values.get("mark_totals")?.split(',').next()?.parse().ok()?,
            canonical: values.get("mark_totals")?.split(',').nth(1)?.parse().ok()?,
            stored: values.get("mark_totals")?.split(',').nth(2)?.parse().ok()?,
            metadata: values.get("mark_totals")?.split(',').nth(3)?.parse().ok()?,
            stamp: values.get("mark_stamp")?.parse().ok()?,
            history_rows: values.get("history_rows")?.parse().ok()?,
        };
        let live_heads_digest = unhex::<32>(values.get("live_heads_digest")?)?;
        // Optional: a record written before this marker existed stays an
        // in-flight run's until its owner is gone, as it was then.
        let returned = values.get("returned").is_some_and(|value| *value == "1");
        Some(Self {
            op_id,
            generation,
            phase,
            started_ms,
            owner_pid,
            owner_pid_start,
            owner_pid_boot,
            owner_pid_namespace,
            tuple,
            live_heads_digest,
            returned,
            installed: InstalledReport::read(&values),
        })
    }

    /// True when the caller's process facts prove the recorded owner is still
    /// live *and* the run has not returned, so this record is an in-flight
    /// run's, not a leftover (§9). A returned run's record stays a leftover
    /// the next call judges even while the owner pid lives: the run released
    /// the writer lane and left its state behind. A record with no owner
    /// facts, or whose owner is gone, is adoptable as before.
    pub(crate) fn owner_provably_live(&self, owner_live: Option<OwnerLiveness>) -> bool {
        !self.returned
            && owner_live.is_some_and(|live| {
                live(
                    self.owner_pid,
                    self.owner_pid_start,
                    self.owner_pid_boot,
                    self.owner_pid_namespace,
                )
            })
    }
}

/// True when `<store>.compact-op` still names `op_id`.
pub(crate) fn op_record_names(store: &Path, op_id: &[u8; 16]) -> bool {
    RunOp::read(store).is_some_and(|recorded| recorded.op_id == *op_id)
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

/// Marks this run's record as returned to its caller before the call replies,
/// so the next `store.compact` judges a leftover even though the owner pid is
/// still alive (§9). Only the run's own record is marked: a record another run
/// wrote in the settle window is never touched.
pub(crate) fn mark_returned(store: &Path, op_id: &[u8; 16]) -> HistoryResult<()> {
    let Some(mut op) = RunOp::read(store) else {
        return Ok(());
    };
    if op.op_id != *op_id || op.returned {
        return Ok(());
    }
    op.returned = true;
    op.write(store)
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
    /// True when the run that wrote the record returned to its caller. A
    /// returned record is a leftover, so its state is `unresolved`, never
    /// `busy`, even while its owner pid is alive.
    pub returned: bool,
}

impl CompactOpStatus {
    /// The `store.status` projection of this operation; `alive` says whether
    /// the owning process is still running. An in-flight live owner is `busy`;
    /// a returned run's leftover is `unresolved` even while its owner pid
    /// lives, and so is a gone owner's. `uncertain` stays the record's own
    /// fact: it is true for every unsettled run, live or leftover.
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
            state: if alive && !self.returned {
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
    RunOp::read(store).map(|op| CompactOpStatus {
        op_id: op.op_id,
        generation: op.generation,
        phase: projected_phase(&op.phase),
        started_ms: op.started_ms,
        owner_pid: op.owner_pid,
        owner_pid_start: op.owner_pid_start,
        owner_pid_boot: op.owner_pid_boot,
        uncertain: true,
        returned: op.returned,
    })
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

/// The §9 SQLite artifact set: the fixed suffixes plus every multi-database
/// super-journal the staged file may have left (`<store>.compact-mj*`).
pub(crate) fn artifact_paths(store: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = ARTIFACT_SUFFIXES
        .iter()
        .map(|suffix| with_suffix(store, suffix))
        .collect();
    let name = store.file_name().map_or_else(
        || store.as_os_str().to_os_string(),
        |name| name.to_os_string(),
    );
    let mut prefix = name;
    prefix.push(".compact-mj");
    let prefix = prefix.to_string_lossy().into_owned();
    if let Some(parent) = store.parent() {
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    paths.push(entry.path());
                }
            }
        }
    }
    paths
}

/// The phase an external reader sees for a stored `phase` value. New runs write
/// invariant `phase=compact`, meaning an admitted run with no saved step, and
/// read as coarse `mark`; a legacy record's phase is kept verbatim.
pub(crate) fn projected_phase(phase: &str) -> String {
    if phase == "compact" {
        "mark".to_owned()
    } else {
        phase.to_owned()
    }
}

/// This run's two scratch paths: `<store>.lfs-rebuild-<catalog>-<op>-<nonce>.db`
/// and the matching `.visited`, direct siblings of the Store.
pub(crate) fn scratch_paths(
    store: &Path,
    catalog_id: &[u8],
    op_id: &[u8; 16],
    nonce: &[u8; 16],
) -> (PathBuf, PathBuf) {
    let stem = format!(
        ".lfs-rebuild-{}-{}-{}",
        hex(catalog_id),
        hex(op_id),
        hex(nonce)
    );
    (
        with_suffix(store, &format!("{stem}.db")),
        with_suffix(store, &format!("{stem}.visited")),
    )
}

/// Reserves `path` exclusively with `create_new`: a preexisting file,
/// directory or symlink refuses once and is never deleted here.
pub(crate) fn reserve_new_file(path: &Path) -> HistoryResult<()> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => drop(file),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(HistoryError::Exists("staged compaction artifact"));
        }
        Err(error) => return Err(io_error(error)),
    }
    Ok(())
}

/// Reserves the fresh target exclusively and opens its load connection (no
/// `CREATE` flag: SQLite opens the file this reservation just made).
pub(crate) fn create_target(target: &Path) -> HistoryResult<Connection> {
    reserve_new_file(target)?;
    let connection = Connection::open_with_flags(
        target,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(db_error)?;
    connection
        .busy_timeout(std::time::Duration::ZERO)
        .map_err(db_error)?;
    Ok(connection)
}

/// One directory entry matching this Store's new scratch naming for a catalog.
pub(crate) struct ScratchMatch {
    pub(crate) path: PathBuf,
    pub(crate) regular: bool,
}

fn lower_hex_prefix(text: &str, len: usize) -> bool {
    text.len() >= len
        && text.is_char_boundary(len)
        && text.as_bytes()[..len]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// `<prefix><32-hex op>-<32-hex nonce>(.db|.visited)[sidecar]`, exact match.
fn scratch_entry_matches(file: &str, prefix: &str, op_hex: Option<&str>) -> bool {
    let Some(rest) = file.strip_prefix(prefix) else {
        return false;
    };
    if !lower_hex_prefix(rest, 32) || !rest[32..].starts_with('-') {
        return false;
    }
    if let Some(want) = op_hex {
        if &rest[..32] != want {
            return false;
        }
    }
    let after_op = &rest[33..];
    if !lower_hex_prefix(after_op, 32) {
        return false;
    }
    let tail = &after_op[32..];
    let ext_len = if tail.starts_with(".db") {
        3
    } else if tail.starts_with(".visited") {
        8
    } else {
        return false;
    };
    let side = &tail[ext_len..];
    side.is_empty() || matches!(side, "-journal" | "-wal" | "-shm") || side.starts_with("-mj")
}

/// Enumerates only the Store's parent directory for new scratch entries of
/// `catalog_id` (and `only_op` when given) and their `-journal`, `-wal`, `-shm`
/// and `-mj*` sidecars. `regular` comes from `symlink_metadata`, never a follow;
/// entries are sorted by path so callers visit them deterministically.
pub(crate) fn matching_scratch(
    store: &Path,
    catalog_id: &[u8],
    only_op: Option<&[u8; 16]>,
) -> std::io::Result<Vec<ScratchMatch>> {
    let Some(name) = store.file_name() else {
        return Ok(Vec::new());
    };
    let prefix = format!(
        "{}.lfs-rebuild-{}-",
        name.to_string_lossy(),
        hex(catalog_id)
    );
    let op_hex = only_op.map(|op| hex(op));
    let parent = store.parent().unwrap_or_else(|| Path::new("."));
    let mut found = Vec::new();
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let file = entry.file_name().to_string_lossy().into_owned();
        if scratch_entry_matches(&file, &prefix, op_hex.as_deref()) {
            let path = entry.path();
            let regular = std::fs::symlink_metadata(&path)?.file_type().is_file();
            found.push(ScratchMatch { path, regular });
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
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
