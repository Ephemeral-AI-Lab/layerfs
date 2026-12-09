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
//! With none mounted, the start goes as any start does (`boot::start`:
//! bundle, image, stop confirmed, ordered incarnation, hello). Just before
//! it stops the old worker, after the image phase, it reads the mounted
//! Workspaces again (one mounted meanwhile is `Busy`, nothing stopped),
//! then moves aside, in the guest, the record of each running Sandbox
//! ([`MachineUsers::carry`], all or nothing). A worker folder with no
//! record is kept by every build's worker start, its run folder with it
//! (`layerfs-sandbox` `record::sweep`), so neither this build's worker nor
//! an older one started meanwhile (an older `layerfs machine start`) sweeps
//! them; the old worker, still serving until it stops, finds no such
//! Sandbox, so nothing new is mounted there. The Sandboxes carried are
//! listed in the machine's record ([`CARRY`]): a start that fails after
//! this keeps them listed and aside, and the next `machine start` of this
//! build starts them again. `with_users::start` starts each carried
//! Sandbox again on the new worker ([`MachineUsers::revive`]), which puts
//! its record back, and drops it from [`CARRY`] once it runs or will not
//! start again; one that may later stays listed: nothing is retried within
//! a call.
//!
//! Lock order: the machine's `start.lock`, then the home lock, as every
//! start takes them (the [`CARRY`] write). The Sandboxes start again after
//! the start lock is released, each under the home lock and its Sandbox
//! lock only while its home record is written; on the worker under its
//! folder's guard, so a second start's revive finds it running.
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
    let guest = |what: &str, body: &str, args: &[&str]| {
        let what = format!("{what} in machine {name}'s guest");
        crate::platform::dispatch::guest_script(&spec, &what, body, args).map_err(machine_refusal)
    };
    let free = || match users.mounted(home, name, &guest)? {
        mounted if mounted.is_empty() => Ok(()),
        mounted => Err(busy(name, &mismatch, &mounted)),
    };
    free()?;
    let mut carried: Option<Vec<String>> = None;
    let mut carry = || -> Result<()> {
        // a Workspace mounted while the image loaded is `Busy` too
        free()?;
        let names = users.carry(home, name, &guest)?;
        let listed = {
            let _lock = home::take(home)?;
            record::update(home, name, |record| with_carried(record, &names))
        };
        if let Err(why) = listed {
            let _ = users.release(home, name, &names, &guest);
            return Err(why);
        }
        carried = Some(names);
        Ok(())
    };
    let started = boot::start(home, name, machine, related, Some(&mut carry), events);
    match (started, carried) {
        (Ok(_), _) => Ok(Some("upgraded")),
        (Err(refusal), Some(names)) if !names.is_empty() => Err(kept(name, refusal, &names)),
        (Err(refusal), _) => Err(refusal),
    }
}

/// `refusal` of a start that failed once it carried Sandboxes `names`:
/// they stay carried, and the message says so.
fn kept(name: &str, mut refusal: SdkRefusal, names: &[String]) -> SdkRefusal {
    refusal.message.push_str(&format!(
        "; its Sandboxes {} stay carried (their records aside on the machine), and \
         `layerfs machine start {}` of this build starts them again once its worker runs",
        names.join(", "),
        shell_word(name)
    ));
    refusal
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
        "machine {name}'s worker is of another build ({described}); replacing it would end the \
         daemons of the Workspaces mounted in its Sandboxes ({}), so nothing was stopped: unmount \
         them with the `layerfs` of the worker's build, then start it again",
        mounted.join(", "),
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
