//! `machine.start` over a worker of another build (2026-12-09, replacing
//! ruling R2): it replaces the worker with this build's and keeps the
//! Sandboxes on the machine, so a runtime upgrade needs no `sandbox remove`,
//! no `sandbox create` and no forced stop.
//!
//! Before it stops anything it reads the Workspaces mounted in those
//! Sandboxes from the worker's own records, through a shell in the guest
//! (`docker exec`, Lima's `ssh`), never through the worker, which this
//! build sends nothing to. Any one refuses the start `Busy`, naming each,
//! and nothing is changed: a Sandbox's daemons end with its worker, and
//! what their Workspaces hold that no Commit took could not be committed
//! any more. Its fix unmounts them with the `layerfs` of the worker's build
//! when one is installed beside this one ([`older_cli`]), then starts again.
//!
//! With none mounted, it marks each running Sandbox's folder in the guest
//! (`carried`, [`MachineUsers::carry`]), so the new worker's start keeps
//! their records and run folders (`layerfs-sandbox`
//! `record::sweep::worker_start`), records them in the machine's record
//! ([`CARRY`]), then stops the old worker and starts this build's as any
//! start does (`boot::start`: stop confirmed, ordered incarnation, hello).
//! `with_users::start` then starts each carried Sandbox again on the new
//! worker ([`MachineUsers::revive`]) and drops it from [`CARRY`] once it
//! runs. A Sandbox that did not start again stays listed, and the next
//! `machine start` tries it once more: nothing is retried within a call.
use super::boot;
use crate::record::adapter_spec::{self as record, refusal as machine_refusal};
use crate::record::machine::MachineRecord;
use crate::{MachineUsers, Related};
use layerfs_home::lock::home;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, shell_word, with_fix, with_next};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The machine record's field listing the Sandboxes a start carries to its
/// new worker, each dropped once it runs there again.
pub const CARRY: &str = "carry";

/// Replaces machine `name`'s worker of another build (`mismatch`, its
/// refusal) with this build's, under its `start.lock`, keeping its
/// Sandboxes (see the module): `Some("upgraded")`, or `Busy` while a
/// Workspace is mounted in one of them.
pub(super) fn replace(
    home: &Path,
    name: &str,
    machine: &MachineRecord,
    (related, users): (Related, &dyn MachineUsers),
    mismatch: SdkRefusal,
    events: &mut Events<'_>,
) -> Result<Option<&'static str>> {
    let spec = record::spec(home, machine).map_err(|r| related.nameless_fix(home, name, r))?;
    let guest = |body: &str, args: &[&str]| {
        let what = format!("reading machine {name}'s Sandbox records in its guest");
        crate::platform::dispatch::guest_script(&spec, &what, body, args).map_err(machine_refusal)
    };
    let mounted = users.mounted(home, name, &guest)?;
    if !mounted.is_empty() {
        return Err(busy(name, &mismatch, &mounted));
    }
    let carried = users.carry(home, name, &guest)?;
    {
        let _lock = home::take(home)?;
        record::update(home, name, |record| with_carried(record, &carried))?;
    }
    boot::start(home, name, machine, related, events)?;
    Ok(Some("upgraded"))
}

/// The Sandboxes machine `name`'s record lists as carried to its worker
/// and not yet running there again; none for a machine with no record.
pub fn carried(home: &Path, name: &str) -> Result<Vec<String>> {
    Ok(MachineRecord::read(home, name)?.map_or_else(Vec::new, |record| listed(&record)))
}

/// The record's [`CARRY`] list.
fn listed(record: &MachineRecord) -> Vec<String> {
    match record.field(CARRY) {
        Some(SdkValue::List(items)) => (items.iter())
            .filter_map(|item| match item {
                SdkValue::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// `record` with `names` added to its [`CARRY`] list, sorted, once each.
fn with_carried(record: MachineRecord, names: &[String]) -> MachineRecord {
    let mut all = listed(&record);
    all.extend(names.iter().cloned());
    all.sort();
    all.dedup();
    with_list(record, all)
}

/// `record` with `list` as its [`CARRY`] list, none when it is empty.
fn with_list(record: MachineRecord, list: Vec<String>) -> MachineRecord {
    match list.is_empty() {
        true => record.without(CARRY),
        false => record.with(
            CARRY,
            SdkValue::List(list.into_iter().map(SdkValue::Text).collect()),
        ),
    }
}

/// Machine `name`'s record with the Sandboxes in `running` dropped from its
/// [`CARRY`] list, under the home lock.
pub fn uncarry(home: &Path, name: &str, running: &[String]) -> Result<()> {
    if running.is_empty() {
        return Ok(());
    }
    let _lock = home::take(home)?;
    record::update(home, name, |record| {
        let left = listed(&record).into_iter();
        let left = left.filter(|sandbox| !running.contains(sandbox)).collect();
        with_list(record, left)
    })
}

/// The `Busy` refusal of a start over a worker of another build while
/// Workspaces are mounted in machine `name`'s Sandboxes (`mounted`,
/// `<sandbox>:<workspace>`): each named in the message and in
/// `detail.next.workspaces`; the fix unmounts them with the `layerfs` of
/// the worker's build when one is installed beside this one, then starts
/// again. Without it no command fixes it here, and the message says so.
fn busy(name: &str, mismatch: &SdkRefusal, mounted: &[String]) -> SdkRefusal {
    let worker = mismatch.detail.get("worker").map(crate::route::Hello::of);
    let bundle = worker.as_ref().and_then(|worker| worker.bundle.clone());
    let cli = bundle.as_deref().and_then(crate::setup::bundle::older_cli);
    let described = worker.map_or_else(|| "another build".to_owned(), |w| w.describe());
    let mut message = format!(
        "machine {name}'s worker is of another build ({described}), and Workspaces are \
         mounted in its Sandboxes: {}. Replacing the worker would end their daemons, and what \
         they hold that no Commit took could not be committed any more, so nothing was \
         stopped. Commit and unmount each with the `layerfs` of the worker's build, then run \
         `layerfs machine start {}` again",
        mounted.join(", "),
        shell_word(name)
    );
    let fix = cli.as_ref().map(|cli| {
        let cli = shell_word(&cli.display().to_string());
        let unmounts = mounted
            .iter()
            .map(|ws| format!("{cli} workspace unmount {}", shell_word(ws)));
        let start = format!("layerfs machine start {}", shell_word(name));
        unmounts
            .chain(std::iter::once(start))
            .collect::<Vec<_>>()
            .join(" && ")
    });
    match (&cli, &bundle) {
        (Some(cli), _) => message.push_str(&format!("; that build's is {}", cli.display())),
        (None, Some(bundle)) => message.push_str(&format!(
            "; no runtime of that build (bundle {bundle}) is installed beside this one"
        )),
        (None, None) => {}
    }
    let listed = mounted.iter().map(SdkValue::text).collect();
    let refusal = with_next(
        refused("Busy", message),
        "workspaces",
        SdkValue::List(listed),
    );
    match fix {
        Some(fix) => with_fix(refusal, fix),
        None => refusal,
    }
}
