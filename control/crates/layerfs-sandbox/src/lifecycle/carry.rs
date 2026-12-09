//! This crate's part of `machine.start` over a worker of another build
//! (`layerfs_machine` `lifecycle::upgrade`, 2026-12-09): the Sandboxes on
//! the machine are kept, their records, images, private roots and homes
//! with them, and start again on the new worker.
//!
//! - [`mounted`]: before anything is stopped, the Workspaces mounted in
//!   them, read from the worker's own records (`sandbox/*/workspace/*.json`
//!   under its root) through a shell in the guest; the old worker is sent
//!   nothing. Any one refuses the start `Busy`.
//! - [`carry`]: just before the old worker stops, the record in the worker
//!   folder of each Sandbox this home records running on the machine is
//!   moved aside ([`CARRIED`]). A worker folder with no record is kept by
//!   every build's worker start, its run folder with it
//!   (`record::sweep::worker_start`), so neither the new worker nor an older
//!   one started meanwhile sweeps it. All or nothing: a folder that cannot
//!   be is `Failed`, every record put back ([`release`]), nothing stopped.
//! - [`revive`]: once the new worker answers, each carried Sandbox is sent
//!   `sandbox.create` with `revive` (`lifecycle::revive` on the worker): its
//!   record comes back, its environment starts again in its own run folder,
//!   over the root's writable layer and home it had, and the home records
//!   its new runtime. One this home no longer records there is released:
//!   its record put back, for the worker's next start to sweep.
use crate::record::sweep::CARRIED;
use crate::record::SandboxRecord;
use crate::route::machine::send::{on_machine, Asked};
use crate::route::machine::{Call, Message, Started};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, shell_word};
use layerfs_machine::platform::DATA;
use layerfs_machine::{GuestScript, Revived};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Prints each Workspace record under worker root `$1`: a line
/// `== <sandbox>`, then the record (at most 64 KiB).
const LIST_MOUNTED: &str = r#"for f in "$1"/sandbox/*/workspace/*.json; do
  [ -f "$f" ] || continue
  s=${f#"$1"/sandbox/}; s=${s%%/*}
  printf '== %s\n' "$s"; head -c 65536 "$f"; printf '\n'
done"#;

/// Moves aside (`$2`) the record of each Sandbox folder named after `$1`
/// (worker root) and `$2`, printing `marked <name>` for one whose record
/// is aside and `absent <name>` for one with none; any failure ends it
/// with a nonzero status.
const MARK: &str = r#"set -e
root=$1; mark=$2; shift 2
for s in "$@"; do
  d="$root/sandbox/$s"
  if [ -L "$d/$mark" ] || { [ -e "$d/$mark" ] && [ ! -f "$d/$mark" ]; }; then
    printf '%s is no file\n' "$d/$mark" >&2
    exit 1
  fi
  if [ -f "$d/record.json" ] && [ ! -L "$d/record.json" ]; then
    mv -f "$d/record.json" "$d/$mark"
    printf 'marked %s\n' "$s"
  elif [ -f "$d/$mark" ] && [ ! -L "$d/$mark" ]; then
    printf 'marked %s\n' "$s"
  else
    printf 'absent %s\n' "$s"
  fi
done"#;

/// Puts back the record [`MARK`] moved aside (`$2`) in each Sandbox folder
/// named after `$1` (worker root) and `$2` that has none.
const UNMARK: &str = r#"set -e
root=$1; mark=$2; shift 2
for s in "$@"; do
  d="$root/sandbox/$s"
  if [ -f "$d/$mark" ] && [ ! -L "$d/$mark" ] && [ ! -e "$d/record.json" ]; then
    mv "$d/$mark" "$d/record.json"
  fi
done"#;

/// The Workspaces mounted in the Sandboxes of machine `machine`'s worker,
/// `<sandbox>:<name>` (`<sandbox>:<id>` for one with no name), as the
/// worker's own records say: read through `guest`, never the worker.
pub fn mounted(_home: &Path, machine: &str, guest: GuestScript<'_>) -> Result<Vec<String>> {
    let what = format!("reading the Workspace records of machine {machine}'s Sandboxes");
    let listing = guest(&what, LIST_MOUNTED, &[DATA])?;
    listed(&listing).map_err(|why| {
        refused(
            "Failed",
            format!(
                "machine {machine}'s Workspace records could not be read in its guest ({why}); \
                 nothing was stopped"
            ),
        )
    })
}

/// The Workspaces [`LIST_MOUNTED`] printed, each `<sandbox>:<name>`.
pub fn listed(listing: &str) -> std::result::Result<Vec<String>, String> {
    let mut records: Vec<(String, String)> = Vec::new();
    for line in listing.lines() {
        match (line.strip_prefix("== "), records.last_mut()) {
            (Some(sandbox), _) => records.push((sandbox.to_owned(), String::new())),
            (None, Some((_, text))) => {
                text.push_str(line);
                text.push('\n');
            }
            (None, None) if line.trim().is_empty() => {}
            (None, None) => return Err(format!("unexpected line {line:?}")),
        }
    }
    let mut mounted = Vec::new();
    for (sandbox, text) in records {
        let at = Path::new(&sandbox);
        let value = layerfs_home::record::file::record_of(at, &text).map_err(|r| r.message)?;
        let name = (value.get_text("name"))
            .or_else(|| value.get_text("id"))
            .ok_or_else(|| format!("a Workspace record of Sandbox {sandbox} names no id"))?;
        mounted.push(format!("{sandbox}:{name}"));
    }
    mounted.sort();
    mounted.dedup();
    Ok(mounted)
}

/// The Sandboxes this home records started on machine `machine` and not
/// ended by a forced `machine stop`, sorted.
pub fn running_on(home: &Path, machine: &str) -> Result<Vec<String>> {
    let on = crate::status::inventory::sandboxes(home)?.into_iter();
    let on = on.filter(|sandbox| sandbox.machine() == machine);
    let on = on.filter(|sandbox| sandbox.has_runtime() && !sandbox.machine_stopped());
    let mut names: Vec<String> = on.map(|sandbox| sandbox.name().to_owned()).collect();
    names.sort();
    Ok(names)
}

/// Moves aside, through `guest`, the record in the worker folder of each
/// Sandbox [`running_on`] machine `machine` ([`CARRIED`]): the Sandboxes
/// carried, every one of them. When [`MARK`] fails, or does not account
/// for each one, it is refused `Failed` and every record is put back.
pub fn carry(home: &Path, machine: &str, guest: GuestScript<'_>) -> Result<Vec<String>> {
    let names = running_on(home, machine)?;
    if names.is_empty() {
        return Ok(names);
    }
    let mut args = vec![DATA, CARRIED];
    args.extend(names.iter().map(String::as_str));
    let what = format!("moving aside the records of machine {machine}'s Sandboxes");
    let marked = guest(&what, MARK, &args)
        .and_then(|printed| accounted(&names, &printed).map_err(|why| refused("Failed", why)));
    let Err(why) = marked else {
        return Ok(names);
    };
    let restored = match release(home, machine, &names, guest) {
        Ok(()) => "every record was put back".to_owned(),
        Err(again) => format!(
            "putting their records back failed too ({}), and `layerfs machine start {}` puts \
             them back as it carries them again",
            again.message,
            shell_word(machine)
        ),
    };
    Err(refused(
        "Failed",
        format!(
            "machine {machine}'s Sandboxes could not be carried to a new worker ({}); nothing \
             was stopped, and {restored}",
            why.message
        ),
    ))
}

/// Whether [`MARK`]'s output `printed` accounts for each of `names` once,
/// `marked` (its record aside) or `absent` (its worker folder holds no
/// record, so there is nothing to keep: its start again is answered
/// `NoSuchSandbox`), and for nothing else.
pub fn accounted(names: &[String], printed: &str) -> std::result::Result<(), String> {
    let mut seen: Vec<&str> = Vec::new();
    for line in printed.lines() {
        let name = (line
            .strip_prefix("marked ")
            .or_else(|| line.strip_prefix("absent ")))
        .filter(|name| names.iter().any(|n| n == name) && !seen.contains(name))
        .ok_or_else(|| format!("unexpected line {line:?}"))?;
        seen.push(name);
    }
    match names.iter().find(|name| !seen.contains(&name.as_str())) {
        Some(missing) => Err(format!("Sandbox {missing} was not accounted for")),
        None => Ok(()),
    }
}

/// Puts back, through `guest`, the records [`carry`] moved aside in the
/// worker folders of Sandboxes `names` on machine `machine`.
pub fn release(
    _home: &Path,
    machine: &str,
    names: &[String],
    guest: GuestScript<'_>,
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let mut args = vec![DATA, CARRIED];
    args.extend(names.iter().map(String::as_str));
    let what = format!("putting back the records of machine {machine}'s Sandboxes");
    guest(&what, UNMARK, &args).map(drop)
}

/// Starts each Sandbox in `carried` again on machine `machine`'s worker,
/// once: each one's outcome, in order. One removed meanwhile, or now
/// recorded on another machine, is released through `guest`.
pub fn revive(
    home: &Path,
    machine: &str,
    carried: &[String],
    guest: GuestScript<'_>,
    events: &mut Events<'_>,
) -> Vec<(String, Revived)> {
    let one = |name: &String, events: &mut Events<'_>| {
        let revived = match revive_one(home, machine, name, guest, events) {
            Ok(revived) => revived,
            Err(refusal) => Revived::Refused(refusal),
        };
        (name.clone(), revived)
    };
    carried.iter().map(|name| one(name, events)).collect()
}

/// [`revive`] of Sandbox `name`: `sandbox.create` with `revive`, then its
/// new runtime recorded under the home and Sandbox locks.
fn revive_one(
    home: &Path,
    machine: &str,
    name: &str,
    guest: GuestScript<'_>,
    events: &mut Events<'_>,
) -> Result<Revived> {
    let record = SandboxRecord::read(home, name)?;
    let Some(record) = record.filter(|r| r.machine() == machine && r.has_runtime()) else {
        release(home, machine, &[name.to_owned()], guest)?;
        return Ok(Revived::Released(format!(
            "Sandbox {name} is no longer recorded running on machine {machine}: its record on \
             the worker was put back, and the worker's next start removes it and its run folder"
        )));
    };
    let place = (record.generation()).map(|g| (machine.to_owned(), g.to_owned()));
    let asked = Asked {
        call: Call::Create {
            platform: None,
            place,
            revive: true,
        },
        message: Message::Absent,
        image: None,
        start: None,
        project: None,
        scope: None,
    };
    let local = crate::route::machine::dispatch::unclosing;
    let answer = on_machine(home, events, &record, asked, local)?;
    let started = Started::read(&answer);
    {
        let _lock = layerfs_home::lock::home::take(home)?;
        let _sandbox = crate::record::lock(home, name)?;
        if let Some(now) = SandboxRecord::read(home, name)?.filter(|r| r.machine() == machine) {
            // a `lost` an earlier read recorded (an older build's, while it
            // was carried) is over: it runs again
            now.started(&started).observed_as(None).write(home)?;
        }
    }
    let left = match answer.get("left") {
        Some(SdkValue::List(items)) => (items.iter())
            .filter_map(|item| match item {
                SdkValue::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    Ok(Revived::Running(left))
}
