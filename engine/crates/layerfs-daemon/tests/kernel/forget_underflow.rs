//! FP-31, underflow and failure custody on a REAL kernel FORGET (R8b track
//! T-J). Specification section 6: "FORGET subtracts the kernel's exact
//! `nlookup`, checks the mount/incarnation and underflow, and releases the
//! lookup lease only at zero. ... A decrement failure preserves the record
//! and custody and stops that cleanup; it is never converted to a successful
//! counter update or automatically retried."
//!
//! The kernel alone never forgets more than it was replied. The adversarial
//! state is therefore made through the public owner port, and the request is
//! the kernel's own: on a live mount a name is looked up, the engine's lookup
//! count is reduced by `|job_client: &layerfs_daemon::OwnerClient, job_route| job_client.kernel_forget(job_route)` through the owner client, and the
//! kernel's FORGET is then asked for by reclaim of the test container's own
//! memory cgroup (`memory.reclaim`; never a system-wide cache drop).
//!
//! - **Row absent.** One lookup, count 1, reduced by 1: the row is gone, and
//!   the kernel's unit of 1 finds none (`OverlayError::Stale`).
//! - **Row too small, the literal underflow branch.** One inode with two
//!   names, each looked up once: count 2, reduced by 1. The row is present
//!   with count 1, and the kernel's one unit of 2 underflows it
//!   (`layerfs-overlay` `lifetime/kernel.rs`, `checked_sub`).
//!
//! The control Service reports the failure without guessing a decrement.
//! Destructive teardown releases
//! the failed request only after the workers exit and the mount is gone.
//!
//! Attempt 1 of this file failed in the test's own bookkeeping, not the
//! product: a Status is itself one owner job (`control/status.rs`), and one
//! retained unit fences its lane, so two inodes on one mount do not give
//! two retained units.
//!
//! Caveat, stated as the audit stated it: this proves custody of a kernel
//! request against engine state made inconsistent through the engine's own
//! public port. It is not a misbehaving kernel.
//!
//! NOT in scope here (plan section 6): a FORGET of a foreign incarnation.
//! The incarnation is the lane's own identity, never kernel input
//! (`layerfs-fuse` `request/inline.rs`).
#![cfg(target_os = "linux")]
use crate::mounted;
use crate::reclaim::Reclaim;
use crate::rig;
use layerfs_daemon::OwnerClient;
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{MountWork, Reply, Request, WorkspaceToken};
use layerfs_vfs::Route;
use mounted::{mount_entry, Harness};
use rig::{root, stamp_tree, Rig};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    process::Command as Process,
    thread,
    time::{Duration, Instant},
};

/// Every bounded readiness or completion observation of the tests.
const WAIT: Duration = Duration::from_secs(5);
/// Bound of one reclaim-until-delivered observation; how many requests the
/// kernel needs before it evicts an inode is its own business.
const RECLAIM: Duration = Duration::from_secs(30);

fn before(what: &str, wait: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + wait;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "bounded observation expired: {what}"
        );
        thread::sleep(Duration::from_millis(2));
    }
}
fn within(what: &str, condition: impl FnMut() -> bool) {
    before(what, WAIT, condition)
}
/// Never leaves a kernel mount behind: if the test unwinds, one lazy
/// umount(8) launched and reaped by the test detaches what is still there.
struct Mounted(String);
impl Drop for Mounted {
    fn drop(&mut self) {
        if mount_entry(&self.0).is_some() {
            let done = Process::new("umount").arg("-l").arg(&self.0).output();
            println!(
                "FP-31 GUARD lazy umount of {} by the test: {:?}",
                self.0,
                done.map(|output| output.status)
            );
        }
    }
}
/// Product expectations that did not hold, reported after the mount is torn
/// down, so a deviation leaves its whole evidence.
#[derive(Default)]
struct Checks(Vec<String>);
impl Checks {
    fn that(&mut self, holds: bool, what: impl FnOnce() -> String) {
        if !holds {
            let what = what();
            println!("FP-31 DEVIATION {what}");
            self.0.push(what);
        }
    }
    fn done(self, name: &str) {
        assert!(
            self.0.is_empty(),
            "{name}: {} product expectations did not hold: {:#?}",
            self.0.len(),
            self.0
        );
    }
}

/// One owner job of the test, attempted once after a bounded wait for a free
/// slot of its class, and awaited within the same bound.
fn job<T>(
    client: &OwnerClient,
    route: Route,
    command: impl FnOnce(
        &layerfs_store_service::OwnerClient,
        layerfs_vfs::Route,
    ) -> Result<T, layerfs_store_service::OwnerError>,
) -> T {
    command(client, route).unwrap_or_else(|error| panic!("{error:?}"))
}
fn engine_mount(client: &OwnerClient, route: Route) -> Option<KernelMount> {
    job(
        client,
        route,
        |job_client: &layerfs_store_service::OwnerClient, job_route| {
            job_client.kernel_retained_mount(job_route)
        },
    )
}
/// One lookup decrement through the public owner port, as
/// `kernel_jobs.rs` submits it: the engine's original answer as text, `Ok`
/// when the job succeeded.
fn decrement(
    client: &OwnerClient,
    route: Route,
    mount: KernelMount,
    serial: u64,
    count: u64,
) -> Result<(), String> {
    client
        .kernel_forget(route, mount, serial, count)
        .map_err(|error| format!("{error:?}"))
}
/// The engine serial of a kernel inode other than the root: the reversible
/// offset of `layerfs-fuse` `attributes.rs` (`Identity::serial`).
fn serial(inode: u64) -> u64 {
    assert!(inode > 1, "not the root inode");
    inode - 1
}

/// Which inconsistency the owner port makes before the kernel's FORGET.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reduced {
    /// Count 1, reduced by 1: no row is left for the kernel's unit of 1.
    Absent,
    /// Count 2 through two names, reduced by 1: the kernel's unit of 2
    /// meets a row with count 1.
    TooSmall,
}

/// The engine's stored counts beside the kernel lookup entries and file
/// custody it keeps in memory, observed through a live route.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Seen {
    counts: layerfs_overlay::StoredCounts,
    owner_details: u64,
}
fn seen(client: &OwnerClient) -> Seen {
    let resources = client.resources().unwrap();
    Seen {
        counts: resources.counts,
        owner_details: resources.open.kernel_entries + resources.open.file_custody,
    }
}
fn work(harness: &Harness, token: WorkspaceToken) -> MountWork {
    harness.status(token).kernel.unwrap().work.unwrap()
}
/// Two consecutive observations with nothing received or admitted and no
/// request completed in between. A readiness wait before one attempt.
fn quiet(harness: &Harness, token: WorkspaceToken) {
    let mut last = None;
    within("connection quiescent", || {
        let now = work(harness, token);
        let settled = now.active == 0 && last == Some(now.completed);
        last = Some(now.completed);
        thread::sleep(Duration::from_millis(10));
        settled
    });
}

/// Why `token`'s mount stopped, as its Workspace's row for the doctor says.
fn stopped_by(harness: &Harness, token: WorkspaceToken) -> Option<String> {
    let call = Request::Sdk(layerfs_protocol::sdk::SdkCall {
        method: "sandbox.doctor_workspaces".into(),
        args: layerfs_protocol::sdk::SdkValue::map([]),
    });
    let Reply::Sdk(page) = harness.service.execute_control(&call).unwrap().reply else {
        panic!("the doctor's page")
    };
    let id = layerfs_store_service::lookup::hex(&token.workspace.to_bytes());
    let Some(layerfs_protocol::sdk::SdkValue::List(rows)) = page.get("workspaces") else {
        panic!("{page:?}")
    };
    rows.iter()
        .find(|row| row.get_text("workspace") == Some(&id))
        .expect("the Workspace's row")
        .get_text("broken")
        .map(str::to_owned)
}

/// Whether `sandbox.list_workspaces`, which `sandbox get` reads, says
/// `token`'s mount stopped (#1426); a serving one has no such field.
fn listed_stopped(harness: &Harness, token: WorkspaceToken) -> Option<bool> {
    use layerfs_protocol::sdk::{SdkCall, SdkValue};
    let call = Request::Sdk(SdkCall {
        method: "sandbox.list_workspaces".into(),
        args: SdkValue::map([
            ("project", SdkValue::text("installed")),
            ("history", SdkValue::Bool(false)),
        ]),
    });
    let Reply::Sdk(answer) = harness.service.execute_control(&call).unwrap().reply else {
        panic!("the Workspaces")
    };
    let id = layerfs_store_service::lookup::hex(&token.workspace.to_bytes());
    let Some(SdkValue::List(rows)) = answer.get("workspaces") else {
        panic!("{answer:?}")
    };
    let row = (rows.iter()).find(|row| row.get_text("workspace") == Some(&id));
    match row.expect("the Workspace's row").get("broken") {
        None => None,
        Some(SdkValue::Bool(stopped)) => Some(*stopped),
        other => panic!("{other:?}"),
    }
}

/// The control-Service scope: custody of the refused unit by counts, and
/// the later Unmount.
fn refused_at_the_service(reduced: Reduced) {
    let name = format!("FP-31 {reduced:?}");
    let reclaim = Reclaim::own();
    let rig = Rig::built(
        match reduced {
            Reduced::Absent => "fp31-absent",
            Reduced::TooSmall => "fp31-small",
        },
        move |source| {
            fs::write(source.join("single"), b"single\n").unwrap();
            if reduced == Reduced::TooSmall {
                fs::hard_link(source.join("single"), source.join("alias")).unwrap();
            }
            stamp_tree(source);
        },
    );
    let h = &rig.harness;
    let client = h.owner.client();
    let helper = h.bind(1);
    if reduced == Reduced::TooSmall {
        crate::fusectl::mount();
    }
    let ready = rig.mount(2);
    let guard = Mounted(ready.directory.clone());
    let token = ready.token;
    let observed = h.service.operation(token).unwrap();
    let route = observed.workspace().route();
    let mut checks = Checks::default();
    quiet(h, token);
    let baseline = seen(observed.overlay());
    assert_eq!(work(h, token).forget_units, 0);
    assert_eq!(stopped_by(h, token), None);
    assert_eq!(listed_stopped(h, token), None);

    // One LOOKUP per name: the kernel's count of the inode.
    let inode = fs::symlink_metadata(root(&ready).join("single"))
        .unwrap()
        .ino();
    let held = match reduced {
        Reduced::Absent => 1,
        Reduced::TooSmall => {
            let alias = fs::symlink_metadata(root(&ready).join("alias")).unwrap();
            assert_eq!(
                (alias.ino(), alias.nlink()),
                (inode, 2),
                "one inode, two names"
            );
            2
        }
    };
    quiet(h, token);
    let looked = seen(observed.overlay());
    // The inode's kernel lookup entry and its file custody.
    assert_eq!(
        looked.owner_details - baseline.owner_details,
        2,
        "{baseline:?} {looked:?}"
    );
    let mount = engine_mount(&client, route).expect("attached engine mount");

    // The engine's count is reduced by one through the public owner port.
    assert_eq!(decrement(&client, route, mount, serial(inode), 1), Ok(()));
    let stolen = seen(observed.overlay());
    match reduced {
        Reduced::Absent => assert_eq!(
            stolen.owner_details, baseline.owner_details,
            "count 1 reduced by 1: the row and its custody are gone"
        ),
        Reduced::TooSmall => assert_eq!(
            stolen.owner_details, looked.owner_details,
            "count 2 reduced by 1: the row is kept"
        ),
    }
    quiet(h, token);
    let staged = work(h, token);
    let jobs = client.diagnostics().unwrap().jobs.iter().sum::<u64>();
    println!(
        "{name} staged: inode={inode} serial={} kernel_count={held} engine_reduced_by=1 owner_details(baseline={} looked={} reduced={}) engine_mount={mount:?}",
        serial(inode),
        baseline.owner_details,
        looked.owner_details,
        stolen.owner_details
    );

    // The kernel's own FORGET of the inode, delivered and disposed. Every
    // Status and every count observation of the test is itself one owner
    // job (`control/status.rs`, `|job_client: &layerfs_daemon::OwnerClient, job_route| job_client.state(job_route)`; `|job_client: &layerfs_daemon::OwnerClient, job_route| job_client.resources(job_route)`), so
    // they are counted and subtracted.
    let (mut requests, mut observations) = (0, 0);
    before("the kernel's FORGET unit was delivered", RECLAIM, || {
        requests += 1;
        observations += 1;
        reclaim.request();
        // The unit is counted before it takes a receive slot and its failure
        // is kept after: only the retained cause, published with the
        // retained count under one lock, shows the refusal settled.
        let now = work(h, token);
        now.forget_units == 1 && now.active == 0 && stopped_by(h, token).is_some()
    });
    let refused = work(h, token);
    let after = seen(observed.overlay());
    let cause = stopped_by(h, token);
    println!("{name}: the doctor's row: stopped={cause:?}");
    checks.that(cause.is_some(), || {
        format!("{name}: the doctor's row does not say the mount stopped")
    });
    // One Status call and one resource observation of this Workspace.
    observations += 2;
    let submitted = client.diagnostics().unwrap().jobs.iter().sum::<u64>() - jobs - observations;
    println!(
        "{name}: reclaim_requests={requests} kernel work {staged:?} -> {refused:?} owner_jobs_since_staged={submitted} (beside the test's {observations} observations) engine_counts_equal_reduced={}",
        after == stolen
    );
    // Refused and retained: the unit is kept with its failure, uncompleted,
    // and its receive worker is free.
    checks.that(
        (refused.forget_units, refused.active) == (1, 0)
            && refused.terminal == 0
            && refused.completed == staged.completed
            && refused.served == staged.served + 1,
        || format!("{name}: the kernel's unit was not retained: {staged:?} -> {refused:?}"),
    );
    // Exactly one decrement job was attempted for it, never a second.
    checks.that(submitted == 1, || {
        format!("{name}: {submitted} owner jobs since the staging beside the test's own, not the unit's one")
    });
    // The failed job changed nothing.
    checks.that(after == stolen, || {
        format!("{name}: the refused decrement changed the engine: {stolen:?} -> {after:?}")
    });
    // No decrement was guessed: the row is exactly as the owner port left it.
    match reduced {
        Reduced::Absent => {
            let again = decrement(&client, route, mount, serial(inode), 1);
            println!("{name}: owner-port decrement of the absent row: {again:?}");
            checks.that(
                again.as_ref().is_err_and(|error| error.contains("Stale")),
                || format!("{name}: a lookup row exists after the refused unit: {again:?}"),
            );
        }
        Reduced::TooSmall => {
            let one = decrement(&client, route, mount, serial(inode), 1);
            let counts = seen(observed.overlay());
            let none = decrement(&client, route, mount, serial(inode), 1);
            println!(
                "{name}: owner-port decrements of the kept row: first={one:?} owner_details={} second={none:?}",
                counts.owner_details
            );
            checks.that(
                one == Ok(()) && counts.owner_details == baseline.owner_details,
                || format!("{name}: the kept row did not hold exactly 1: {one:?} {counts:?}"),
            );
            checks.that(
                none.as_ref().is_err_and(|error| error.contains("Stale")),
                || format!("{name}: the row held more than 1: {none:?}"),
            );
        }
    }
    // Every later request is refused; the first one writes the log line.
    for name in ["later", "again"] {
        let refused = fs::symlink_metadata(root(&ready).join(name)).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(nix::libc::EIO));
    }
    assert_eq!(listed_stopped(h, token), Some(true));
    let status = h.status(token);
    println!(
        "{name}: before the Unmount: activity={:?} mounted={:?}",
        status.activity,
        status.kernel.as_ref().map(|kernel| kernel.mounted)
    );

    drop(observed);
    assert!(mount_entry(&ready.directory).is_some());
    assert_eq!(stopped_by(h, token), cause);
    assert_eq!(work(h, token).forget_units, 1);
    end_with_retained_forget(h, token);
    assert!(mount_entry(&ready.directory).is_none());
    drop(guard);
    within("broken Workspace released", || {
        client
            .observe_cleanup(None, token.namespace, token.workspace.to_bytes())
            .unwrap()
    });
    let again = rig.mount(3);
    let guard = Mounted(again.directory.clone());
    assert_eq!(fs::read(root(&again).join("single")).unwrap(), b"single\n");
    h.unmount(&again);
    drop(guard);
    assert_eq!(
        h.release(helper).unwrap().reply,
        Reply::Unmounted(helper, layerfs_protocol::daemon::CommitKnowledge::Absent)
    );
    drop(client);
    rig.finish();
    checks.done(&name);
}

// The receipt records the refused FORGET, even after the connection
// drained: the in-process drain receipt still counts the one retained
// request. The caller checks that actual namespace custody disappears.
fn end_with_retained_forget(h: &Harness, token: WorkspaceToken) {
    let done = h.try_unmount(token).unwrap();
    let Reply::ForceUnmounted(closed) = done.reply else {
        panic!("missing forced receipt")
    };
    assert_eq!(closed.token, token);
    let drained = done
        .kernel
        .as_ref()
        .expect("the drained connection receipt");
    assert_eq!(
        (
            drained.work.active,
            drained.work.retained,
            drained.opcodes.forget_units
        ),
        (0, 1, 1),
        "{:?}",
        drained.work
    );
}

/// FP-31, the kernel's FORGET of a reference the engine no longer records:
/// the decrement is refused, the unit is retained, nothing is guessed, and
/// discard releases the Workspace. It runs in a child, whose
/// log says once that the mount stopped.
#[test]
fn fp31_a_kernel_forget_of_a_removed_row_is_retained_until_discard() {
    const CHILD: &str = "LAYERFS_FORGET_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return refused_at_the_service(Reduced::Absent);
    }
    let test = "forget_underflow::fp31_a_kernel_forget_of_a_removed_row_is_retained_until_discard";
    let child = Process::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&child.stderr);
    print!("{}", String::from_utf8_lossy(&child.stdout));
    assert!(child.status.success(), "{log}");
    let lines: Vec<_> = (log.lines())
        .filter(|line| line.starts_with("LAYERFS_MOUNT_STOPPED /"))
        .collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].ends_with(": Stale"), "{log}");
}

/// FP-31, the literal underflow branch: the kernel's one unit of 2 against a
/// row the owner port reduced to 1.
#[test]
fn fp31_a_kernel_forget_of_two_against_a_row_of_one_underflows_and_the_row_keeps_exactly_one() {
    refused_at_the_service(Reduced::TooSmall);
}

/// Unlink evicts the last name on this mount without reclaiming any other
/// mount's pages. The kernel sends FORGET for its own outstanding lookup.
#[test]
fn unlink_with_a_missing_lookup_releases_each_broken_generation() {
    crate::fusectl::mount();
    let rig = Rig::built("forget-unlink", |source| {
        fs::write(source.join("single"), b"single\n").unwrap();
        stamp_tree(source);
    });
    let h = &rig.harness;
    let client = h.owner.client();
    for tag in [2, 3] {
        let ready = rig.mount(tag);
        let _guard = Mounted(ready.directory.clone());
        let token = ready.token;
        let route = h.service.operation(token).unwrap().workspace().route();
        let file = root(&ready).join("single");
        let inode = fs::symlink_metadata(&file).unwrap().ino();
        let mount = engine_mount(&client, route).unwrap();
        decrement(&client, route, mount, serial(inode), 1).unwrap();
        fs::remove_file(file).unwrap();
        within("failed FORGET", || {
            let now = work(h, token);
            now.forget_units == 1 && now.active == 0 && stopped_by(h, token).is_some()
        });
        assert!(stopped_by(h, token).is_some());
        assert!(mount_entry(&ready.directory).is_some());
        end_with_retained_forget(h, token);
        assert!(mount_entry(&ready.directory).is_none());
        within("namespace gone", || {
            client
                .observe_cleanup(None, token.namespace, token.workspace.to_bytes())
                .unwrap()
        });
    }
    let again = rig.mount(4);
    assert_eq!(fs::read(root(&again).join("single")).unwrap(), b"single\n");
    h.unmount(&again);
    drop(client);
    rig.finish();
}
