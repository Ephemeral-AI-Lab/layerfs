//! What an ended move left (#536 §7.1, §7.3, H4–H6; #225 step 2): a copy
//! of the Store on the machine its record does not name. The record is the
//! truth (`settle`): an interrupted move whose owner is gone is settled by the
//! next move (`resolve`), recording any leftover copy or partial transfer in
//! `leftovers` (while still reading legacy `incoming_on` and
//! `last_transfer.retired: false`), and deleted lazily before the move runs.
//! The copy the record names is never touched, and nothing is deleted while
//! another operation holds the Store.

use crate::admin::record::intent;
use crate::admin::record::settle::{self, Caller, Kind, Settled, Side};
use crate::admin::record::store::{self, StoreRecord, StoreRef};
use crate::Related;
use layerfs_home::record::intent::{self as op, Op, Standing};
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{refused, with_fix};
use layerfs_machine::record::machine::MachineRecord;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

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
/// `machine` truth without byte I/O (#225 R2). Returns `None` if the owner
/// is alive, the intent is `worker-close` or not a move, or `machine` does
/// not match either side of the move.
pub fn settle(record: &StoreRecord, op: &Op) -> Result<Option<Settled>> {
    if op.owner_alive() || op.phase() == intent::WORKER_CLOSE || !intent::is_move(op.name()) {
        return Ok(None);
    }
    let (Some(from), Some(to)) = (op.args().get_text("from"), op.args().get_text("to")) else {
        return Ok(None);
    };
    let Ok(machine) = record.machine() else {
        return Ok(None);
    };
    let cleared = record.clone().without(op::FIELD);
    let at = settle::stamp();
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
                at,
            })
            .into_iter()
            .collect();
        return Ok(Some(Settled {
            side: Side::Before,
            record: cleared,
            left,
        }));
    }
    if machine == to {
        let unretired = record
            .field("last_transfer")
            .is_some_and(|last| last.get("retired") == Some(&SdkValue::Bool(false)));
        let left = if unretired {
            vec![settle::Leftover {
                kind: Kind::StoreCopy,
                on: from.to_owned(),
                by: op.id().to_owned(),
                at,
            }]
        } else {
            Vec::new()
        };
        return Ok(Some(Settled {
            side: Side::After,
            record: cleared,
            left,
        }));
    }
    Ok(None)
}

fn push_unique(found: &mut Vec<Leftover>, item: Leftover) {
    if !found.iter().any(|existing| existing.on == item.on) {
        found.push(item);
    }
}

/// The copies `record` says ended moves (or an interrupted `store.remove`)
/// may have left on machines the record does not name: read from any dead
/// `store.move` intent, `leftovers`, legacy `last_transfer.retired: false`,
/// and legacy `incoming_on`. Empty while another operation runs or while a
/// non-move/non-remove unresolved intent holds the Store.
pub fn leftover(record: &StoreRecord) -> Vec<Leftover> {
    let Ok(machine) = record.machine() else {
        return Vec::new();
    };
    let op = record.op();
    if op
        .as_ref()
        .is_some_and(|op| op.standing() == Standing::Running)
    {
        return Vec::new();
    }
    let mut found = Vec::new();
    // an interrupted `store.remove` names the copies it had not cleaned yet
    if let Some(op) = op
        .as_ref()
        .filter(|op| op.standing() == Standing::Unresolved && op.name() == intent::REMOVE)
    {
        if let Some(on) = op.args().get_text("leftover").filter(|on| *on != machine) {
            push_unique(
                &mut found,
                Leftover {
                    call: intent::REMOVE.to_owned(),
                    from: on.to_owned(),
                    to: machine.clone(),
                    on: on.to_owned(),
                },
            );
        }
        if let Some(SdkValue::List(extra)) = op.args().get("leftovers") {
            for entry in extra {
                if let SdkValue::Text(on) = entry {
                    if on != &machine {
                        push_unique(
                            &mut found,
                            Leftover {
                                call: intent::REMOVE.to_owned(),
                                from: on.clone(),
                                to: machine.clone(),
                                on: on.clone(),
                            },
                        );
                    }
                }
            }
        }
        collect_recorded(record, &machine, &mut found);
        found.retain(|item| item.on != machine);
        return found;
    }
    if op
        .as_ref()
        .is_some_and(|op| op.standing() == Standing::Unresolved && !intent::is_move(op.name()))
    {
        return Vec::new();
    }
    if let Some(op) = op
        .as_ref()
        .filter(|op| intent::is_move(op.name()) && op.phase() != intent::WORKER_CLOSE)
    {
        if let (Some(from), Some(to), Ok(Some(settled))) = (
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
    let unretired_entry = unretired(record, machine);
    for item in settle::leftovers(record) {
        match item.kind {
            Kind::Partial => {
                let from = if item.on != machine {
                    machine.to_owned()
                } else {
                    here().unwrap_or(machine).to_owned()
                };
                push_unique(
                    found,
                    Leftover {
                        call: intent::MOVE.to_owned(),
                        from,
                        to: item.on.clone(),
                        on: item.on,
                    },
                );
            }
            Kind::StoreCopy => {
                if let Some(unret) = unretired_entry.as_ref().filter(|u| u.on == item.on) {
                    push_unique(found, unret.clone());
                } else {
                    let from = if item.on != machine {
                        machine.to_owned()
                    } else {
                        here().unwrap_or(machine).to_owned()
                    };
                    push_unique(
                        found,
                        Leftover {
                            call: intent::MOVE.to_owned(),
                            from,
                            to: item.on.clone(),
                            on: item.on,
                        },
                    );
                }
            }
            Kind::BackupStaged | Kind::RestoreStaging | Kind::Compaction => {}
        }
    }
    if let Some(unret) = unretired_entry {
        push_unique(found, unret);
    }
    if let Some(part) = partial(record, machine) {
        push_unique(found, part);
    }
}

/// A `last_transfer` that did not retire its source's copy: the record names
/// the Store's new machine, and the copy is on the other side.
fn unretired(record: &StoreRecord, machine: &str) -> Option<Leftover> {
    let last = record.field("last_transfer")?;
    if last.get("retired") != Some(&SdkValue::Bool(false)) {
        return None;
    }
    let side = |field| last.get_text(field).map(str::to_owned);
    let (from, to) = (side("from")?, side("to")?);
    (machine == to).then(|| Leftover {
        call: intent::MOVE.to_owned(),
        on: from.clone(),
        from,
        to,
    })
}

/// A move to a machine that failed certain at `send`, `verify` or `install` left a
/// partial copy on its target and dropped the intent that named it
/// ([`note_incoming`] recorded it).
fn partial(record: &StoreRecord, machine: &str) -> Option<Leftover> {
    let on = match record.field("incoming_on") {
        Some(SdkValue::Text(on)) => on.clone(),
        _ => return None,
    };
    let from = here()?;
    (on != machine).then(|| Leftover {
        call: intent::MOVE.to_owned(),
        from: from.to_owned(),
        to: on.clone(),
        on,
    })
}

/// The machine a move from the machine whose calls run in this process
/// ([`here`]) may have left a partial copy
/// (`store.sqlite.incoming`) on: its target, read from the move's intent while
/// the record holds one, else from `leftovers` (`partial`) or legacy `incoming_on`.
pub fn partial_on(record: &StoreRecord) -> Option<String> {
    let sent = record
        .op()
        .filter(|op| intent::is_move(op.name()))
        .filter(|op| here().is_some_and(|here| op.args().get_text("from") == Some(here)))
        .filter(|op| !matches!(op.phase(), "check" | "snapshot"))
        .and_then(|op| op.args().get_text("to").map(str::to_owned));
    if sent.is_some() {
        return sent;
    }
    if let Some(item) = settle::leftovers(record)
        .into_iter()
        .find(|item| item.kind == Kind::Partial && Some(item.on.as_str()) != here())
    {
        return Some(item.on);
    }
    match record.field("incoming_on") {
        Some(SdkValue::Text(machine)) => Some(machine.clone()),
        _ => None,
    }
}

/// Records that a certain failure of a move to `to` left a partial copy
/// there in `leftovers` (replacing legacy `incoming_on`), so the doctor
/// reports it and the next `store.move` or `store.remove` deletes it.
pub fn note_incoming(home: &Path, name: &str, to: &str, by: &str) -> Result<()> {
    let _store = store::lock(home, name)?;
    let record = StoreRecord::of(home, name)?;
    settle::add_leftover(
        record,
        settle::Leftover {
            kind: Kind::Partial,
            on: to.to_owned(),
            by: by.to_owned(),
            at: settle::stamp(),
        },
    )
    .write(home)
}

/// Settles any dead `store.move` intent and deletes leftover copies recorded on
/// Store `name` before the next move to `to` starts (#225 step 2).
/// An unresolved intent belonging to a different call or move target still
/// refuses `Unresolved` without deleting anything.
pub fn resolve(home: &Path, name: &str, to: &str, related: Related) -> Result<()> {
    let record = settle::touch(home, name, Caller::Move { to })?;
    record.unheld()?;
    settle::clean(home, name, related)
}

/// Under the Store's lock: drops `op` while it is still the operation `id`,
/// clears any leftover recorded by `id` (and legacy `incoming_on`), and marks
/// a `last_transfer` not yet retired as retired.
pub fn retired(home: &Path, name: &str, id: &str) -> Result<()> {
    let _store = store::lock(home, name)?;
    let mut now = StoreRecord::of(home, name)?;
    if now.op().is_some_and(|held| held.id() == id) {
        now = now.without(layerfs_home::record::intent::FIELD);
    }
    now = settle::remove_leftover(now, id);
    // the copy this call cleared or replaced is no longer on that machine
    if now.field("incoming_on").is_some() {
        now = now.without("incoming_on");
    }
    if let Some(last) = now.field("last_transfer").cloned() {
        if last.get("retired") == Some(&SdkValue::Bool(false)) {
            let last = layerfs_home::disk::with_field(last, "retired", SdkValue::Bool(true));
            now = now.with("last_transfer", last);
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
