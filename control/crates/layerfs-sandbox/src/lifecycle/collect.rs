//! Design D (#848 §6.5): collect the records of a Sandbox whose runtime the
//! machine confirmed gone.
//!
//! The order is the design's and is not interchangeable: take the kind-5 name
//! key exclusively, read **both** sides' `record.json` inside it, perform a
//! fresh per-generation Store read, write the advisory phase marker, delete
//! the worker record and then the home record, release. Every rule below is
//! load-bearing:
//!
//! - a present-but-unreadable record on either side is `left(record-unreadable)`
//!   and nothing is deleted: a record that cannot be read may be a live one;
//! - two present records take the normal path;
//! - one present and one absent with a **same-generation** tombstone or
//!   `.reconcile` marker (the evidence of an unfinished sweep) continues with
//!   the present side;
//! - both absent means nothing is left to delete: clear the marker;
//! - one absent with no such evidence is an orphan (`left(orphan)`), and the
//!   surviving record is kept: no sweep ever deletes by name on the strength
//!   of the other side being gone (INV-ORPHAN);
//! - the phase is advisory only. A later sweep never trusts `intents-ended`:
//!   it redoes the record check and the fresh read before every delete, and a
//!   stale `intents-ended` beside a live intent is reset to
//!   `confirmed-stopped` on recovery (no skip path; `D-skip` is open).
//!
//! The Store-side read and the deletes run under the same exclusive key
//! ([`layerfs_store::admin::route::mount_intents::with_name_key`]), so a named
//! registration can never insert between the fresh read and the delete.
//!
//! On a machine other than this host the worker's own record is read and
//! deleted by the worker's `sandbox.forget`, an RPC sent **inside** this
//! sweep's kind-5 exclusive section: the two-side record check, the fresh
//! Store read, the phase and both deletes then share one key, which is
//! design D's condition 1 (#848 §6.5). The worker re-reads its own record
//! and compares the marker's machine and generation before deleting, so a
//! same-name create G+1 is `Busy`, never deleted by name. An unreachable
//! worker, or one that does not confirm this generation, keeps both records
//! and writes `left(worker-record)`.
//!
//! Residuals this module states instead of hiding:
//!
//! - the key is the Store's, so a non-host SQLite Store whose directory is
//!   not visible to this home cannot be opened here. The sweep refuses
//!   **before** it takes the key, the record check or the phase: it keeps
//!   both records and writes `left(store-unreadable)`, never mistaking the
//!   unreadable Store for an unreachable worker (`left(worker-record)`) or
//!   for a key another holder has (`left(name-key-busy)`). Design D §6.5
//!   condition 3 requires such a deployment to share the Store directory
//!   (or use the fallback): this module does not invent a lock the two sides
//!   cannot both see. (This is the code comment; the frozen dossier is not
//!   edited.)
//! - a `left(place-less)` row (a named mount intent with no generation) cannot
//!   be attributed to `(machine, sandbox) + generation`; it blocks the delete.
//! - §7.12's per-generation Store-service read is **not** implemented as a
//!   paged `{machine, sandbox, generation, cursor}` call. This sweep uses
//!   [`layerfs_history::HistoryCatalog::gc_sandbox_intents`]: one complete
//!   snapshot of every live intent that names this Sandbox (including rows
//!   that name no machine, which the older machine-scoped read silently
//!   omitted), read in one transaction. There is no `op_id` keyset because
//!   there is no second page a row could vanish between; the read is not
//!   reused and no cursor is kept. The Store-level `place_less` scalar and its
//!   owner-evidence exclusion are not implemented: every row of this name it
//!   cannot attribute blocks as `left(place-less)`, including a row whose
//!   owner the Store could prove dead (a live-lock the operator repair
//!   `store repair-mount-holders` resolves, never a delete). The read is
//!   direct: a Store that only a worker can open is `left(store-unreadable)`.
//!   These are conservative (they never delete more), and they are the stated
//!   narrow scope of design D here, not a silent gap.
use crate::lifecycle::mount_intents::store_of;
use crate::record::{exec, lock as sandbox_lock, SandboxRecord, SandboxTombstone};
use crate::route::machine::Call;
use layerfs_history::{compare_place, GcIntent, GcIntentKind, PlaceOrder};
use layerfs_home::disk::{self, paths};
use layerfs_home::log::lines::log_line;
use layerfs_home::names::HOST_MACHINE;
use layerfs_home::record::side::{read_side, SideRecord};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::route::mount_intents::NameKeyError;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The per-Sandbox marker directory, beside `sandbox/<name>/`, never inside a
/// record folder a listing mistakes for a Sandbox.
pub const MARKER_DIR: &str = ".reconcile";

/// The marker a sweep writes once the runtime is confirmed stopped and before
/// the fresh read: the phase is advisory, but its presence is the
/// same-generation evidence of an unfinished sweep (design D §6.5).
pub const CONFIRMED_STOPPED: &str = "confirmed-stopped";

/// The phase written once the fresh per-generation read is empty, immediately
/// before the deletes. It is **not** a permission: a later sweep redoes every
/// check.
pub const INTENTS_ENDED: &str = "intents-ended";

/// The audit log under the home's `log/`; `scan` and `left` lines share it with
/// the run-root sweep's `record`/`worker_forget` lines.
const SWEEP_LOG: &str = "sweep.jsonl";

/// What one sweep did, for its one `scan` line and its caller.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counts {
    /// Sandbox folders read (a record that cannot be read still counts).
    pub records: usize,
    /// Records selected as confirmed-stopped candidates.
    pub candidates: usize,
    /// Sandbox records deleted.
    pub removed: usize,
    /// `left` lines written.
    pub left: usize,
    /// Candidates a later round or sweep must retry.
    pub deferred: usize,
}

/// Every reason a `left` line carries: the closed set design D's boundary
/// reports (#848 §6.5). A scan writes at most one `left` line per Sandbox, and
/// [`Reason::ALL`] is the whole vocabulary. `store-unreadable` (this home
/// cannot open the Store, so nothing is read or taken), `worker-record` (the
/// worker side is unreachable or did not confirm this generation) and
/// `name-key-busy` (another holder has the kind-5 name key) are three
/// distinct refusals, never one word.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    /// A present `record.json` cannot be read.
    RecordUnreadable,
    /// The worker side's record is unreachable or does not confirm this
    /// generation (design D §6.5 condition 1).
    WorkerRecord,
    /// The record under the name changed generation or machine under the key.
    RecordChanged,
    /// One side is gone without same-generation evidence (INV-ORPHAN).
    Orphan,
    /// A live mount intent of this generation holds the Store.
    MountLive,
    /// A mount intent with no generation cannot be attributed.
    PlaceLess,
    /// The Store cannot be opened from this home: a non-host SQLite Store
    /// whose directory is not visible here, a missing Store, or an open that
    /// failed. Nothing is read, taken, written or deleted.
    StoreUnreadable,
    /// The phase marker could not be written.
    MarkerUnwritable,
    /// The tombstone could not be written.
    TombstoneUnwritable,
    /// The records could not be deleted.
    DeleteFailed,
    /// Another holder has the kind-5 name key (or the Store is busy): the
    /// sweep leaves this name to the next scan.
    NameKeyBusy,
    /// The key section ran, but its key could not be released afterwards. The
    /// section's effect stands and the next scan re-reads.
    NameKeyUnreleased,
}

impl Reason {
    /// Every reason, in the order this module may write them: the closed set.
    pub const ALL: [Self; 12] = [
        Self::RecordUnreadable,
        Self::WorkerRecord,
        Self::RecordChanged,
        Self::Orphan,
        Self::MountLive,
        Self::PlaceLess,
        Self::StoreUnreadable,
        Self::MarkerUnwritable,
        Self::TombstoneUnwritable,
        Self::DeleteFailed,
        Self::NameKeyBusy,
        Self::NameKeyUnreleased,
    ];

    /// The `reason` field of a `left` line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RecordUnreadable => "record-unreadable",
            Self::WorkerRecord => "worker-record",
            Self::RecordChanged => "record-changed",
            Self::Orphan => "orphan",
            Self::MountLive => "mount-live",
            Self::PlaceLess => "place-less",
            Self::StoreUnreadable => "store-unreadable",
            Self::MarkerUnwritable => "marker-unwritable",
            Self::TombstoneUnwritable => "tombstone-unwritable",
            Self::DeleteFailed => "delete-failed",
            Self::NameKeyBusy => "name-key-busy",
            Self::NameKeyUnreleased => "name-key-unreleased",
        }
    }

    /// The sentence of a `left` line: what the refusal means for the operator.
    #[must_use]
    pub const fn sentence(self) -> &'static str {
        match self {
            Self::RecordUnreadable => "a present record cannot be read, so nothing is deleted",
            Self::WorkerRecord => {
                "the worker side's record is not reachable or did not confirm this generation, so \
                 nothing is deleted"
            }
            Self::RecordChanged => {
                "the record under this name changed generation or machine, so nothing is deleted"
            }
            Self::Orphan => {
                "one side's record is gone without same-generation evidence: an orphan is kept, \
                 never deleted by name"
            }
            Self::MountLive => "a live mount intent of this generation holds the Store",
            Self::PlaceLess => "a mount intent with no generation cannot be attributed; it stays",
            Self::StoreUnreadable => {
                "the Store cannot be opened from this home, so nothing is read, taken or deleted"
            }
            Self::MarkerUnwritable => {
                "the phase marker could not be written, so nothing is deleted"
            }
            Self::TombstoneUnwritable => {
                "the tombstone could not be written, so nothing is deleted"
            }
            Self::DeleteFailed => "the records could not be deleted; the next sweep retries",
            Self::NameKeyBusy => {
                "a registration holds the name key, so the sweep leaves this name to the next scan"
            }
            Self::NameKeyUnreleased => {
                "the name key could not be released after the section; the next scan re-reads"
            }
        }
    }
}

/// The decision the record check alone reaches, before any Store read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Step {
    /// Continue with the fresh read, phase and deletes.
    Continue,
    /// Nothing is left of this name: clear the marker.
    ClearMarker,
    /// Keep everything and write one `left` with this reason.
    Leave(Reason),
}

/// The record check of design D §6.5, as a pure decision: the home side, the
/// worker side (`None` when this side cannot see it), and whether a
/// same-generation tombstone or marker proves an earlier sweep started.
///
/// The order of the arms is the contract: an unreadable present record wins
/// over every other shape, and an orphan leaves rather than deletes.
#[must_use]
pub fn record_check(home: &SideRecord, worker: Option<&SideRecord>, evidence: bool) -> Step {
    if matches!(home, SideRecord::Unreadable) || worker == Some(&SideRecord::Unreadable) {
        return Step::Leave(Reason::RecordUnreadable);
    }
    let worker_present = worker.map(SideRecord::present);
    match (home.present(), worker_present) {
        // The worker side is not visible from this process: never delete its
        // record, and never delete the home record beside it either.
        (true, None) => Step::Leave(Reason::WorkerRecord),
        (false, None) => Step::ClearMarker,
        (true, Some(true)) => Step::Continue,
        (false, Some(false)) => Step::ClearMarker,
        (true, Some(false)) | (false, Some(true)) => {
            if evidence {
                Step::Continue
            } else {
                Step::Leave(Reason::Orphan)
            }
        }
    }
}

/// The same-generation evidence that an unfinished sweep exists: a tombstone
/// of the record's generation, or a marker of it. A value of another
/// generation, another machine or another home is no evidence.
#[must_use]
pub fn evidence(home: &Path, record: &SandboxRecord) -> bool {
    let Some(generation) = record.generation() else {
        return false;
    };
    let name = record.name();
    let machine = record.machine();
    if machine.is_empty() {
        return false;
    }
    if let Ok(Some(tombstone)) = SandboxTombstone::read(home, machine, name) {
        if tombstone.machine == machine
            && compare_place(&tombstone.generation, generation) == PlaceOrder::Equal
        {
            return true;
        }
    }
    match read_marker(home, name) {
        Some(marker) => {
            marker.machine == machine
                && compare_place(&marker.generation, generation) == PlaceOrder::Equal
        }
        None => false,
    }
}

/// One `.reconcile/<name>.json` marker: the machine and generation a sweep was
/// retiring and the advisory phase it reached.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Marker {
    /// The machine the record named.
    pub machine: String,
    /// The generation the sweep read.
    pub generation: String,
    /// [`CONFIRMED_STOPPED`] or [`INTENTS_ENDED`].
    pub phase: String,
}

/// The marker file of Sandbox `name` in `home`.
pub fn marker_path(home: &Path, name: &str) -> PathBuf {
    home.join("sandbox")
        .join(MARKER_DIR)
        .join(format!("{name}.json"))
}

/// The marker of Sandbox `name`, if it has one and it decodes.
#[must_use]
pub fn read_marker(home: &Path, name: &str) -> Option<Marker> {
    let value = disk::read_record(&marker_path(home, name)).ok().flatten()?;
    Some(Marker {
        machine: value.get_text("machine").unwrap_or("").to_owned(),
        generation: value.get_text("generation").unwrap_or("").to_owned(),
        phase: value.get_text("phase").unwrap_or("").to_owned(),
    })
}

fn write_marker(home: &Path, name: &str, marker: &Marker) -> Result<(), SdkRefusal> {
    let path = marker_path(home, name);
    if let Some(parent) = path.parent() {
        disk::private_dir(parent)?;
    }
    disk::write_entity(
        &path,
        &SdkValue::map([
            ("machine", SdkValue::text(&marker.machine)),
            ("generation", SdkValue::text(&marker.generation)),
            ("phase", SdkValue::text(&marker.phase)),
            ("at_ms", SdkValue::Int(disk::now_ms())),
        ]),
    )
}

fn clear_marker(home: &Path, name: &str) {
    let _ = std::fs::remove_file(marker_path(home, name));
}

/// What one candidate's exclusive section decided.
enum Removed {
    Deleted,
    Cleared,
    Leave(Reason),
}

/// Whether `intents` (the Store's live rows at the record's machine) hold a
/// mount of this generation, or one that cannot be attributed to it.
///
/// A named row of the same generation is a live intent (leave, no phase); a
/// named row with no generation is place-less and also leaves; a row of
/// another generation belongs to a recreated name and is not this sweep's.
#[must_use]
pub fn intents_for<'a>(
    intents: impl IntoIterator<Item = &'a GcIntent>,
    name: &str,
    generation: &str,
) -> (usize, usize) {
    let mut matching = 0;
    let mut place_less = 0;
    for intent in intents {
        if intent.kind != GcIntentKind::Mount || intent.sandbox.as_deref() != Some(name) {
            continue;
        }
        match intent.sandbox_generation.as_deref() {
            Some(seen) if seen == generation => matching += 1,
            Some(_) => {}
            None => place_less += 1,
        }
    }
    (matching, place_less)
}

/// Deletes Sandbox folder `dir` of `name` under the home's `sandbox/`: the
/// entity lock is held for the re-check and the atomic rename to
/// `sandbox/.trash-*` (the name is released at once), the deletion runs
/// outside it, so a slow `remove_dir_all` never delays a create.
fn delete_folder(home: &Path, name: &str, dir: &Path) -> Result<(), SdkRefusal> {
    let lock = sandbox_lock(home, name)?;
    crate::lifecycle::registry::forget(dir)?;
    let trash = home
        .join("sandbox")
        .join(format!(".trash-{name}-{}", disk::now_ms()));
    std::fs::rename(dir, &trash).map_err(failed)?;
    drop(lock);
    let _ = std::fs::remove_dir_all(&trash);
    Ok(())
}

/// The worker side of a Sandbox on another machine, read (or deleted) by
/// the worker's `sandbox.forget` (design D, #848 §5.B step 4). The caller
/// holds the Store's kind-5 name key while this runs, so the record check,
/// the fresh read and the worker delete are one exclusive section: a named
/// registration cannot insert between them.
///
/// `delete: false` is the record check's read; `delete: true` is the second
/// phase, after the fresh read and the phase marker. A worker that cannot be
/// reached, or whose record names another generation/machine, is an `Err`:
/// the caller keeps both records and writes `left(worker-record)`.
fn worker_forget(
    home: &Path,
    record: &SandboxRecord,
    generation: &str,
    delete: bool,
) -> Result<SideRecord, SdkRefusal> {
    let call = Call::Forget {
        machine: record.machine().to_owned(),
        generation: generation.to_owned(),
        delete,
    };
    let mut sink = |_| {};
    let mut events = Events::new(&mut sink);
    let answer = crate::route::machine::send::on_machine(
        home,
        &mut events,
        record,
        call,
        crate::route::machine::dispatch::unclosing,
    )?;
    match answer.get_text("kind") {
        Some("Present") => Ok(SideRecord::Present {
            machine: answer.get_text("machine").unwrap_or("").to_owned(),
            generation: answer.get_text("generation").map(str::to_owned),
        }),
        Some("Gone") => Ok(SideRecord::Absent),
        _ => Err(refused(
            "Failed",
            "the worker's sandbox.forget answer is not one this build reads",
        )),
    }
}

/// The record a side report names, when it is the generation this sweep
/// selected: `None` for an absent side, `Some(false)` for a present record
/// of another generation/machine.
fn same_generation(side: &SideRecord, machine: &str, generation: &str) -> Option<bool> {
    match side {
        SideRecord::Present {
            machine: seen_machine,
            generation: seen_generation,
        } => Some(seen_machine == machine && seen_generation.as_deref() == Some(generation)),
        SideRecord::Absent | SideRecord::Unreadable => None,
    }
}

/// One `left` line for Sandbox `name`: one per scan, its reason from the
/// closed set, and `why` naming the refusal behind a boundary leave.
fn left_line(rows: &mut Vec<SdkValue>, home: &Path, name: &str, reason: Reason, why: Option<&str>) {
    let mut value = SdkValue::map([
        ("at", SdkValue::Int(disk::now_ms())),
        ("pid", SdkValue::Int(i64::from(std::process::id()))),
        ("kind", SdkValue::text("left")),
        ("sandbox", SdkValue::text(name)),
        (
            "path",
            SdkValue::text(paths::sandbox_dir(home, name).display().to_string()),
        ),
        ("reason", SdkValue::text(reason.as_str())),
        ("message", SdkValue::text(reason.sentence())),
    ]);
    if let Some(why) = why {
        if let SdkValue::Map(fields) = &mut value {
            fields.push(("why".to_owned(), SdkValue::text(why)));
        }
    }
    let _ = log_line(home, SWEEP_LOG, &value);
    rows.push(value);
}

/// Design D's sweep over `home`: one pass over the home's Sandbox records.
///
/// Only a record with at least one daemon, no Running op, no live command, a
/// generation and a same-generation tombstone or marker is a candidate. For
/// one candidate it takes the kind-5 name key exclusively and runs the record
/// check, the fresh Store read, the phase and the deletes. A `ready` Sandbox
/// and one a machine did not confirm stopped are never candidates and get no
/// `left` line.
///
/// The one `scan` line is written last, whatever happened: it is the
/// completion record the operator and the tests read.
///
/// # Errors
///
/// Only an unreadable `sandbox/` listing; every per-Sandbox failure is a
/// `left` line, so one bad record never fails the sweep.
pub fn records(home: &Path) -> Result<SdkValue, SdkRefusal> {
    let started = Instant::now();
    let mut counts = Counts::default();
    let mut left = Vec::new();
    for name in paths::names(&home.join("sandbox")).map_err(failed)? {
        if name.starts_with('.') {
            continue;
        }
        counts.records += 1;
        let dir = paths::sandbox_dir(home, &name);
        let home_side = read_side(&dir);
        if home_side == SideRecord::Unreadable {
            left_line(&mut left, home, &name, Reason::RecordUnreadable, None);
            counts.left += 1;
            continue;
        }
        let Some(record) = SandboxRecord::read(home, &name).ok().flatten() else {
            // no record and no daemons: the run-root sweep's business
            continue;
        };
        // Selection: a `ready` Sandbox, one being created/removed, one with a
        // live command, or one whose daemons no machine proved dead is no
        // candidate. Evidence of a confirmed stop is the same-generation
        // tombstone or marker.
        if record.op().is_some() {
            continue;
        }
        if record.generation().is_none()
            || record.machine().is_empty()
            || record.stores().is_empty()
        {
            continue;
        }
        if let Some(running) = exec::running(&dir) {
            if !running.is_empty() {
                continue;
            }
        }
        if !evidence(home, &record) {
            continue;
        }
        let generation = record.generation().unwrap_or_default().to_owned();
        let machine = record.machine().to_owned();
        counts.candidates += 1;
        // The boundary is the Store's own: a Store this home cannot open has
        // no kind-5 key here, so the sweep refuses before the key, the record
        // check and the phase (design D §6.5 condition 3). The worker side is
        // probed inside the key (below), where its `sandbox.forget` delete
        // also runs, so the two-side check and the delete share one exclusive
        // section.
        let store = match record.stores().first() {
            Some(store) => store.clone(),
            None => continue,
        };
        let args = match store_of(home, &store) {
            Ok(args) => args,
            Err(why) => {
                // No Store this home can resolve: the same boundary, and the
                // reason says so.
                left_line(&mut left, home, &name, Reason::StoreUnreadable, Some(&why));
                counts.left += 1;
                continue;
            }
        };
        // The gate and everything the deletes rest on: the record check
        // again, the fresh read, the phase, the deletes.
        let outcome = layerfs_store::admin::route::mount_intents::with_name_key(
            &args,
            &name,
            true,
            |history| {
                // Re-read both sides inside the key: a registration that held
                // the shared key before us changed the record after the
                // outside-the-key read. On another machine the worker side is
                // read by `sandbox.forget` (read-only phase) under this same
                // key; an unreachable worker keeps both records.
                let home_now = read_side(&dir);
                // A record that changed generation/machine under this name is
                // not the one this sweep selected: never delete either side.
                if same_generation(&home_now, &machine, &generation) == Some(false) {
                    return Ok(Removed::Leave(Reason::RecordChanged));
                }
                let worker_now = if machine == HOST_MACHINE {
                    Some(home_now.clone())
                } else {
                    match worker_forget(home, &record, &generation, false) {
                        Ok(side) => Some(side),
                        Err(_) => return Ok(Removed::Leave(Reason::WorkerRecord)),
                    }
                };
                if worker_now
                    .as_ref()
                    .is_some_and(|side| same_generation(side, &machine, &generation) == Some(false))
                {
                    return Ok(Removed::Leave(Reason::RecordChanged));
                }
                match record_check(&home_now, worker_now.as_ref(), true) {
                    Step::Continue => {}
                    Step::ClearMarker => {
                        clear_marker(home, &name);
                        return Ok(Removed::Cleared);
                    }
                    Step::Leave(reason) => return Ok(Removed::Leave(reason)),
                }
                // A fresh per-generation read. Any failure is no proof: keep
                // the records and say why (a Store that cannot answer is not
                // an empty one).
                let intents = match history.gc_sandbox_intents(&machine, &name) {
                    Ok(intents) => intents,
                    Err(_) => return Ok(Removed::Leave(Reason::StoreUnreadable)),
                };
                let (matching, place_less) = intents_for(&intents, &name, &generation);
                if matching > 0 {
                    // A live intent: leave, no phase, no delete. A stale
                    // `intents-ended` from a crash is reset to the phase a
                    // stopped runtime has (the reset is tidiness; the safety
                    // is this re-read).
                    reset_stale_phase(home, &name, &machine, &generation);
                    return Ok(Removed::Leave(Reason::MountLive));
                }
                if place_less > 0 {
                    reset_stale_phase(home, &name, &machine, &generation);
                    return Ok(Removed::Leave(Reason::PlaceLess));
                }
                // Phase: advisory, written only now that the fresh read is
                // empty.
                let marker = Marker {
                    machine: machine.clone(),
                    generation: generation.clone(),
                    phase: INTENTS_ENDED.to_owned(),
                };
                if write_marker(home, &name, &marker).is_err() {
                    return Ok(Removed::Leave(Reason::MarkerUnwritable));
                }
                // Tombstone before the record: without it a later scan has no
                // same-generation evidence and would keep the survivor. It is
                // written only now, after the runtime was confirmed and the
                // intents read empty.
                let retired = SandboxTombstone {
                    name: name.clone(),
                    machine: machine.clone(),
                    generation: generation.clone(),
                    retired_ms: disk::now_ms(),
                };
                if retired.write(home).is_err() {
                    return Ok(Removed::Leave(Reason::TombstoneUnwritable));
                }
                // Worker first, then home, both inside the held key. The
                // delete phase re-reads the worker record and compares the
                // generation again, so a same-name create G+1 that slipped
                // past the check is `Busy`, never deleted by name.
                let worker_present = machine != HOST_MACHINE
                    && matches!(worker_now, Some(SideRecord::Present { .. }));
                if worker_present && worker_forget(home, &record, &generation, true).is_err() {
                    return Ok(Removed::Leave(Reason::WorkerRecord));
                }
                // Then re-read both records and delete the surviving side.
                // On this host home and worker are the same folder, deleted
                // once below; on another machine the worker side just went,
                // so the home side is the one left to delete.
                if machine != HOST_MACHINE {
                    let home_after = read_side(&dir);
                    if same_generation(&home_after, &machine, &generation) == Some(false) {
                        return Ok(Removed::Leave(Reason::RecordChanged));
                    }
                    match record_check(&home_after, Some(&SideRecord::Absent), true) {
                        Step::Continue => {}
                        Step::ClearMarker => {
                            clear_marker(home, &name);
                            return Ok(Removed::Cleared);
                        }
                        Step::Leave(reason) => return Ok(Removed::Leave(reason)),
                    }
                }
                match delete_folder(home, &name, &dir) {
                    Ok(()) => {
                        clear_marker(home, &name);
                        Ok(Removed::Deleted)
                    }
                    Err(_) => Ok(Removed::Leave(Reason::DeleteFailed)),
                }
            },
        );
        match outcome {
            Ok(Removed::Deleted) => counts.removed += 1,
            Ok(Removed::Cleared) => {}
            Ok(Removed::Leave(reason)) => {
                left_line(&mut left, home, &name, reason, None);
                counts.left += 1;
            }
            // The three boundaries are distinct words. `store-unreadable`: the
            // Store cannot be opened from this home, so nothing was read,
            // taken or deleted. `name-key-busy`: another holder has the key.
            // `name-key-unreleased`: the section ran but its key did not come
            // back; the section's effect stands.
            Err(NameKeyError::StoreUnreadable(refusal)) => {
                left_line(
                    &mut left,
                    home,
                    &name,
                    Reason::StoreUnreadable,
                    Some(&refusal.message),
                );
                counts.left += 1;
            }
            Err(NameKeyError::Busy(refusal)) => {
                left_line(
                    &mut left,
                    home,
                    &name,
                    Reason::NameKeyBusy,
                    Some(&refusal.message),
                );
                counts.left += 1;
            }
            Err(NameKeyError::Body(refusal)) => {
                left_line(
                    &mut left,
                    home,
                    &name,
                    Reason::NameKeyUnreleased,
                    Some(&refusal.message),
                );
                counts.left += 1;
            }
        }
    }
    // Both sides gone: a marker whose name has no home record any more is the
    // tail of a sweep that finished deleting, and nothing is left to do but
    // forget it. Only on this host can the worker side be known gone with the
    // home record (it is the same home); another machine's marker is kept
    // until its worker record can be checked, so a docker crash tail never
    // loses its evidence.
    let marker_dir = home.join("sandbox").join(MARKER_DIR);
    if let Ok(entries) = std::fs::read_dir(&marker_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(std::ffi::OsStr::to_str) else {
                continue;
            };
            if paths::sandbox_dir(home, name).exists() {
                continue;
            }
            match read_marker(home, name) {
                Some(marker) if marker.machine == HOST_MACHINE => clear_marker(home, name),
                _ => {}
            }
        }
    }
    let scan = SdkValue::map([
        ("at", SdkValue::Int(disk::now_ms())),
        ("pid", SdkValue::Int(i64::from(std::process::id()))),
        ("kind", SdkValue::text("scan")),
        ("path", SdkValue::text(home.display().to_string())),
        ("outcome", SdkValue::text("completed")),
        (
            "counts",
            SdkValue::map([
                ("records", SdkValue::Int(u64_i64(counts.records))),
                ("candidates", SdkValue::Int(u64_i64(counts.candidates))),
                ("removed", SdkValue::Int(u64_i64(counts.removed))),
                ("left", SdkValue::Int(u64_i64(counts.left))),
                ("deferred", SdkValue::Int(u64_i64(counts.deferred))),
            ]),
        ),
        (
            "elapsed_ms",
            SdkValue::Int(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)),
        ),
        // The left lines are returned to the caller, not repeated in the scan
        // line: they are already appended to the same log.
        ("left", SdkValue::List(left)),
    ]);
    // The one `scan` line is the completion record of the trigger's contract
    // (#848 §7.13): a failed write means the scan has no observable line, so
    // the caller refuses instead of reporting success.
    log_line(home, SWEEP_LOG, &scan)?;
    Ok(scan)
}

/// Resets a stale `intents-ended` to `confirmed-stopped` when a fresh read
/// finds a live intent: the phase never skips a check, and the reset keeps the
/// marker honest for the next scan.
pub fn reset_stale_phase(home: &Path, name: &str, machine: &str, generation: &str) {
    let Some(marker) = read_marker(home, name) else {
        return;
    };
    if marker.phase != INTENTS_ENDED || marker.machine != machine || marker.generation != generation
    {
        return;
    }
    let _ = write_marker(
        home,
        name,
        &Marker {
            machine: machine.to_owned(),
            generation: generation.to_owned(),
            phase: CONFIRMED_STOPPED.to_owned(),
        },
    );
}

fn u64_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
