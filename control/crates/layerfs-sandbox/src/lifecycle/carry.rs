//! This crate's part of `machine.start` over a worker of another build
//! (`layerfs_machine` `lifecycle::upgrade`, 2026-12-09): the Sandboxes on
//! the machine are kept, their records, images, private roots and homes
//! with them, and start again on the new worker.
//!
//! - [`mounted`]: before anything is stopped, the Workspaces mounted in
//!   them, read from the worker's own records (`sandbox/*/workspace/*.json`
//!   under its root) through a shell in the guest; the old worker is sent
//!   nothing. Any one refuses the start `Busy`.
//! - [`carry`]: the worker folder of each Sandbox this home records running
//!   on the machine gets the marker [`CARRIED`], so the new worker's start
//!   keeps its records and run folder (`record::sweep::worker_start`).
//! - [`revive`]: once the new worker answers, each carried Sandbox is sent
//!   `sandbox.create` with `revive` (`lifecycle::revive` on the worker): its
//!   environment starts again in its own run folder, over the root's
//!   writable layer and home it had, and the home records its new runtime.
use crate::record::sweep::CARRIED;
use crate::record::SandboxRecord;
use crate::route::machine::send::{on_machine, Asked};
use crate::route::machine::{Call, Message, Started};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::refused;
use layerfs_machine::platform::DATA;
use layerfs_machine::GuestScript;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Prints each Workspace record under worker root `$1`: a line
/// `== <sandbox>`, then the record (at most 64 KiB).
const LIST_MOUNTED: &str = r#"for f in "$1"/sandbox/*/workspace/*.json; do
  [ -f "$f" ] || continue
  s=${f#"$1"/sandbox/}; s=${s%%/*}
  printf '== %s\n' "$s"; head -c 65536 "$f"; printf '\n'
done"#;

/// Marks the folder of each Sandbox named after `$1` (worker root) and `$2`
/// (the marker) that records a start, and prints its name.
const MARK: &str = r#"root=$1; mark=$2; shift 2
for s in "$@"; do
  d="$root/sandbox/$s"
  [ -f "$d/record.json" ] || continue
  : > "$d/$mark" && printf '%s\n' "$s"
done"#;

/// The Workspaces mounted in the Sandboxes of machine `machine`'s worker,
/// `<sandbox>:<name>` (`<sandbox>:<id>` for one with no name), as the
/// worker's own records say: read through `guest`, never the worker.
pub fn mounted(_home: &Path, machine: &str, guest: GuestScript<'_>) -> Result<Vec<String>> {
    let listing = guest(LIST_MOUNTED, &[DATA])?;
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

/// Marks, through `guest`, the worker folder of each Sandbox
/// [`running_on`] machine `machine` with [`CARRIED`]: the Sandboxes marked
/// (one whose worker folder records no start is not).
pub fn carry(home: &Path, machine: &str, guest: GuestScript<'_>) -> Result<Vec<String>> {
    let names = running_on(home, machine)?;
    if names.is_empty() {
        return Ok(names);
    }
    let mut args = vec![DATA, CARRIED];
    args.extend(names.iter().map(String::as_str));
    let marked = guest(MARK, &args)?;
    let marked = marked
        .lines()
        .filter(|line| names.iter().any(|n| n == line));
    Ok(marked.map(str::to_owned).collect())
}

/// Starts each Sandbox in `carried` again on machine `machine`'s worker,
/// once: each one's outcome, in order. One removed meanwhile, or now
/// recorded on another machine, has nothing to start.
pub fn revive(
    home: &Path,
    machine: &str,
    carried: &[String],
    events: &mut Events<'_>,
) -> Vec<(String, Result<()>)> {
    let one = |name: &String, events: &mut Events<'_>| {
        (name.clone(), revive_one(home, machine, name, events))
    };
    carried.iter().map(|name| one(name, events)).collect()
}

/// [`revive`] of Sandbox `name`: `sandbox.create` with `revive`, then its
/// new runtime recorded under the home and Sandbox locks.
fn revive_one(home: &Path, machine: &str, name: &str, events: &mut Events<'_>) -> Result<()> {
    let Some(record) = SandboxRecord::read(home, name)? else {
        return Ok(());
    };
    if record.machine() != machine || !record.has_runtime() {
        return Ok(());
    }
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
    let started = Started::read(&on_machine(home, events, &record, asked, local)?);
    let _lock = layerfs_home::lock::home::take(home)?;
    let _sandbox = crate::record::lock(home, name)?;
    match SandboxRecord::read(home, name)? {
        Some(now) if now.machine() == machine => now.started(&started).write(home),
        _ => Ok(()),
    }
}
