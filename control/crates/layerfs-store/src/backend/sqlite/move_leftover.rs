//! What an ended move left (#536 §7.1, §7.3, H4–H6; #225 step 2): a copy
//! of the Store on the machine its record does not name. The record is the
//! truth (`settle`): an interrupted move whose owner is gone is settled by the
//! next move (`resolve`), recording any leftover copy or partial transfer in
//! `leftovers` (while still reading legacy `incoming_on` and
//! `last_transfer.retired: false`), and deleted lazily before the move runs.
//! The copy the record names is never touched, and nothing is deleted while
//! another operation holds the Store.

use crate::admin::record::intent;
use crate::admin::record::leftovers;
use crate::admin::record::settle::{self, Decided, Kind, Settled};
use crate::admin::record::store::{self, StoreRecord, StoreRef};
use crate::Related;
use layerfs_home::disk::now_ms;
use layerfs_home::record::intent::{self as op, Op};
use layerfs_home::record::settle::Decision;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{refused, with_fix};
use layerfs_machine::record::machine::MachineRecord;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// A Store copy its record does not name, left by an ended move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    /// The call that left it: `store.move`, or `store.remove` for an
    /// interrupted remove.
    pub call: String,
    /// That call's source machine.
    pub from: String,
    /// That call's target machine.
    pub to: String,
    /// The machine that may hold the copy.
    pub on: String,
}

/// Decides a dead owner's `store.move` intent from the Store record's
/// `machine` truth without byte I/O (#225 R2): the source still named is
/// `Before`, the target named is `After`; a record naming neither cannot
/// tell.
pub(crate) fn settle(record: &StoreRecord, op: &Op) -> Decided {
    let Ok(machine) = record.machine() else {
        return Ok(Decision::CannotTell(settle::busy(
            record.name(),
            op,
            "its record does not identify the active machine",
        )));
    };
    // A legacy marker with no arguments settles as stopped without
    // authorizing any cleanup. Preserve a present but unreadable route.
    if op.to_record().get("args").is_none() {
        return Ok(Decision::Before(Settled::kept(record)));
    }
    let (from, to) = match (op.args().get_text("from"), op.args().get_text("to")) {
        (Some(from), Some(to)) if !from.is_empty() && !to.is_empty() && from != to => (from, to),
        _ => {
            return Ok(Decision::CannotTell(settle::busy(
                record.name(),
                op,
                "its record does not identify both sides of the move",
            )))
        }
    };
    let cleared = record.clone().without(op::FIELD);
    if machine == from {
        let kind = if matches!(op.phase(), "send" | "verify") {
            Some(Kind::Partial)
        } else if matches!(op.phase(), "install" | "record") {
            Some(Kind::StoreCopy)
        } else if op.uncertain() {
            Some(if matches!(op.phase(), "check" | "snapshot") {
                Kind::Partial
            } else {
                Kind::StoreCopy
            })
        } else {
            None
        };
        let left = kind
            .map(|kind| settle::Leftover {
                kind,
                on: to.to_owned(),
                by: op.id().to_owned(),
                at: now_ms(),
            })
            .into_iter()
            .collect();
        return Ok(Decision::Before(Settled {
            record: cleared,
            left,
            projects: None,
        }));
    }
    if machine == to {
        // Publication already recorded the original copy. Legacy transfer
        // hints remain visible but cannot give a cleanup op deletion rights.
        return Ok(Decision::After(Settled {
            record: cleared,
            left: Vec::new(),
            projects: None,
        }));
    }
    Ok(Decision::CannotTell(settle::busy(
        record.name(),
        op,
        &format!("its record names machine {machine}, neither {from} nor {to}"),
    )))
}

fn push_unique(found: &mut Vec<Leftover>, item: Leftover) {
    if !found.iter().any(|existing| existing.on == item.on) {
        found.push(item);
    }
}

/// The copies `record` says ended moves (or a settled `store.remove`, whose
/// undeleted copies are `leftovers`) may have left on machines the record
/// does not name: read from any dead `store.move` intent, `leftovers`,
/// legacy `last_transfer.retired: false`, and legacy `incoming_on`. Empty
/// while another operation runs.
pub fn leftover(record: &StoreRecord) -> Vec<Leftover> {
    let Ok(machine) = record.machine() else {
        return Vec::new();
    };
    let op = record.op();
    if op.as_ref().is_some_and(Op::owner_alive) {
        return Vec::new();
    }
    let mut found = Vec::new();
    if let Some(op) = op
        .as_ref()
        .filter(|op| intent::is_move(op.name()) && op.phase() != intent::WORKER_CLOSE)
    {
        if let (Some(from), Some(to), Ok(Decision::Before(settled) | Decision::After(settled))) = (
            op.args().get_text("from"),
            op.args().get_text("to"),
            settle(record, op),
        ) {
            for item in settled.left {
                push_unique(
                    &mut found,
                    Leftover {
                        call: intent::MOVE.to_owned(),
                        from: from.to_owned(),
                        to: to.to_owned(),
                        on: item.on,
                    },
                );
            }
        }
    }
    collect_recorded(record, &machine, &mut found);
    found
}

fn collect_recorded(record: &StoreRecord, machine: &str, found: &mut Vec<Leftover>) {
    for item in leftovers::pending_cleanups(record) {
        if !matches!(item.kind, Kind::StoreCopy | Kind::Partial) || item.on == machine {
            continue;
        }
        let (from, to) = if leftovers::was_source(record, &item) {
            (item.on.clone(), machine.to_owned())
        } else {
            (machine.to_owned(), item.on.clone())
        };
        push_unique(
            found,
            Leftover {
                call: intent::MOVE.to_owned(),
                from,
                to,
                on: item.on,
            },
        );
    }
}

/// Settles any dead `op` and deletes the leftovers recorded on Store `name`
/// before the next move starts ([`leftovers::clean`]).
pub fn resolve(home: &Path, name: &str, related: Related, stop: Option<&AtomicBool>) -> Result<()> {
    leftovers::clean(home, name, leftovers::Caller::before(related), stop)
}

/// Under the Store's lock: drops `op` while it is still the operation `id`,
/// clears the source copy recorded by `id` and a matching legacy
/// `incoming_on`. Transfer history stays immutable. The source's copy is gone
/// when this runs, so a stop does not end it: the lock is waited for as any
/// record write waits, bounded (S2, B4).
pub fn retired(home: &Path, name: &str, held: &Op) -> Result<()> {
    let _store = store::lock(home, name)?;
    let mut now = StoreRecord::of(home, name)?;
    let id = held.id();
    if now.field(op::FIELD) != Some(held.to_record()) {
        return Err(refused("Conflict", "move ownership changed"));
    }
    let from = held
        .args()
        .get_text("from")
        .ok_or_else(|| refused("Conflict", "the source of the retiring move is missing"))?;
    now = settle::remove_leftover(now.finish_op(intent::MOVE), from, id);
    // Only this move's target was installed. A different legacy address
    // still names a possible partial belonging to an earlier move.
    if let Some(on) = now.text("incoming_on") {
        if held.args().get_text("to") == Some(on) && now.sqlite_machine() == Some(on) {
            now = now.without("incoming_on");
        }
    }
    now.write(home)
}

/// The machine whose calls run in this process (`native` on macOS and
/// Linux), one end of every move (C13); none on a host where every
/// machine has a worker.
fn here() -> Option<&'static str> {
    layerfs_machine::in_process()
}

/// `store.move`: the machine sqlite Store `record` is on, from which it
/// goes to `to`, or `None` when it is on `to` already (`unchanged`).
pub fn can_move(home: &Path, record: &StoreRecord, to: &str) -> Result<Option<String>> {
    let name = record.name();
    let on = sqlite_machine(record)?;
    if on == to {
        return Ok(None);
    }
    let here = here().ok_or_else(|| layerfs_machine::none_in_process("store.move"))?;
    if on != here && to != here {
        return Err(with_fix(
            refused(
                "InvalidInput",
                format!(
                    "Store {name} is on machine {on}: a Store moves only to or from machine \
                     {here}, whose calls run in this process; `layerfs store move {name} {here}` \
                     brings it there first"
                ),
            ),
            format!("layerfs store move {name} {here}", name = shell_word(name)),
        ));
    }
    if to != here && MachineRecord::read(home, to)?.is_none() {
        return Err(refused("NotFound", format!("no machine named {to}")));
    }
    Ok(Some(on))
}

/// The machine of sqlite Store `record`; a PostgreSQL Store never moves.
fn sqlite_machine(record: &StoreRecord) -> Result<String> {
    if let StoreRef::Postgres { .. } = record.store_ref()? {
        return Err(refused(
            "InvalidInput",
            format!(
                "Store {} is a PostgreSQL database; it does not move",
                record.name()
            ),
        ));
    }
    record.machine()
}
