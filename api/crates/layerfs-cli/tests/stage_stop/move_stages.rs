//! `store.move`, push (this host to the worker) and pull (back), stopped at
//! each stage boundary: check, snapshot, send, verify, install, record (the
//! commit point) and retire.
use crate::fixture::{call, noise, spawn_worker, WorkerProc};
use crate::gate::{park, Kill};
use crate::invariants::{
    assert_settled_invariants, branch_heads, DoctorCheck, FileCheck, LeftoverScope, MountCheck,
    SettledExpect,
};
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

const WORKER: &str = "docker";
const TEXT: &str = "the moved bytes\n";

/// Which way the Store moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// From this host to the worker.
    Push,
    /// From the worker back to this host.
    Pull,
}

impl Way {
    fn sides(self) -> (&'static str, &'static str) {
        match self {
            Way::Push => (HOST_MACHINE, WORKER),
            Way::Pull => (WORKER, HOST_MACHINE),
        }
    }
}

struct Home {
    home: PathBuf,
    scratch: PathBuf,
    worker: WorkerProc,
    heads: Vec<(String, String)>,
}

impl Drop for Home {
    fn drop(&mut self) {
        crate::common::remove_home(&self.home);
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

/// A Store `s` of about 12 MB (two send pieces) with project `s/p`, on
/// this host for a push, on the worker for a pull.
fn home(tag: &str, way: Way) -> Home {
    let home = crate::common::tempdir(&format!("stage-mv-{tag}-home"));
    let scratch = crate::common::tempdir(&format!("stage-mv-{tag}-scratch"));
    let src = scratch.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), TEXT).unwrap();
    std::fs::write(src.join("big.bin"), noise(12 << 20)).unwrap();
    call(&home, &["home", "init"]);
    let worker = spawn_worker(&scratch, &home, WORKER);
    call(&home, &["store", "create", "s"]);
    call(&home, &["project", "init", "s/p", src.to_str().unwrap()]);
    let heads = branch_heads(&home, "s/p");
    if way == Way::Pull {
        call(&home, &["store", "move", "s", WORKER]);
    }
    Home {
        home,
        scratch,
        worker,
        heads,
    }
}

fn mount_on(machine: &str) -> MountCheck<'static> {
    if machine == HOST_MACHINE {
        MountCheck::Host {
            project: "s/p",
            from_branch: "main",
            verify_path: Some("/a.txt"),
            verify_text: Some(TEXT),
        }
    } else {
        MountCheck::NotApplicable("Store is on worker docker")
    }
}

fn expect<'a>(
    h: &'a Home,
    phase: Option<&'a str>,
    committed: bool,
    machine: &'a str,
    retired: Option<bool>,
    leftovers: Option<LeftoverScope<'a>>,
) -> SettledExpect<'a> {
    SettledExpect {
        call: "store.move",
        phase,
        committed,
        machine: Some(machine),
        retired,
        format_status: None,
        branch_heads: Some(("s/p", &h.heads)),
        file: Some(FileCheck::Read {
            project: "s/p",
            branch: "main",
            path: "/a.txt",
            expected_text: Some(TEXT),
        }),
        mount: mount_on(machine),
        leftovers,
    }
}

/// What a cooperative stop at a boundary answers.
#[derive(Clone, Copy, Debug)]
enum Coop {
    /// `Stopped`, in the boundary's phase or the next one (the call may
    /// enter the next phase before its stop check meets the stop), the
    /// answer and `last_op` naming the same one.
    Stopped(&'static str),
    /// Past the last stoppable step: the call finishes and says so (S2).
    Finishes,
}

/// No line of `log/uncertain.jsonl`: a cooperative stop is a definite
/// outcome, never an uncertain one (B7).
fn nothing_uncertain(home: &Path) {
    let log = home.join("log").join("uncertain.jsonl");
    let lines = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(lines.trim().is_empty(), "uncertain.jsonl: {lines}");
}

/// One case: the move parked at `point` (in phase `phase`, before or after
/// the commit point as `committed` says) and stopped by `how`.
fn case(way: Way, point: &str, phase: &str, coop: Coop, committed: bool, how: Kill) {
    let tag = format!("{way:?}-{point}-{how:?}").to_lowercase();
    let h = home(&tag, way);
    let (from, to) = way.sides();
    let at = if committed { to } else { from };
    let parked = park(&h.home, &["store", "move", "s", to], "store.move", point);
    // A killed process leaves the last recovery boundary. A cooperative
    // stop below reports its precise live progress instead.
    let mut landed = match phase {
        "snapshot" => "check",
        "verify" => "send",
        "record" => "install",
        other => other,
    }
    .to_owned();
    if let Some(ended) = parked.stop(how) {
        nothing_uncertain(&h.home);
        match coop {
            Coop::Finishes => {
                // S2: the source's copy is gone, so the answer (a success,
                // or `Stopped` with `retired: true`) and the record say
                // it was retired
                let retired = ended.refusal().and_then(|r| r.get("detail").cloned());
                let retired = retired.and_then(|d| d.get("retired").cloned());
                assert!(
                    ended.status.code() == Some(0) || retired == Some(SdkValue::Bool(true)),
                    "{point}: {ended:?}"
                );
                assert_settled_invariants(
                    &h.home,
                    "s",
                    &expect(&h, None, true, to, Some(true), None),
                );
                return;
            }
            Coop::Stopped(next) => {
                // I7: the answer names the phase, the commit and where
                assert_eq!(ended.status.code(), Some(130), "{point}: {ended:?}");
                let refusal = ended
                    .refusal()
                    .unwrap_or_else(|| panic!("{point}: no refusal: {ended:?}"));
                assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
                let detail = refusal.get("detail").cloned().unwrap_or_default();
                let said = detail.get_text("phase").unwrap_or_default().to_owned();
                assert!(said == phase || said == next, "{point}: {refusal:?}");
                assert_eq!(
                    detail.get("committed"),
                    Some(&SdkValue::Bool(committed)),
                    "{refusal:?}"
                );
                assert_eq!(detail.get_text("where"), Some(at), "{refusal:?}");
                landed = said;
            }
        }
    }
    // I1–I3: usable at once, exactly one side, `last_op` names the phase
    // (for a cooperative stop, the one the answer named)
    let retired = committed.then_some(false);
    assert_settled_invariants(
        &h.home,
        "s",
        &expect(&h, Some(&landed), committed, at, retired, None),
    );
    // I4: the move again does the work, or answers `unchanged`
    let again = call(&h.home, &["store", "move", "s", to, "--detail"]);
    let outcome = if committed { "unchanged" } else { "moved" };
    assert_eq!(again.get_text("outcome"), Some(outcome), "{again:?}");
    // I5: the next maintenance call leaves nothing on either side
    call(&h.home, &["store", "compact", "s"]);
    let doctor = if to == HOST_MACHINE {
        DoctorCheck::StoreOnly
    } else {
        DoctorCheck::None
    };
    let clean = LeftoverScope {
        other_root: Some(&h.worker.root),
        doctor,
    };
    // the re-run, `moved` or `unchanged`, cleared `last_op`
    let settled = expect(&h, None, true, to, Some(true), Some(clean));
    assert_settled_invariants(&h.home, "s", &settled);
}

#[test]
fn stopped_snapshot_needs_no_worker_to_remove_the_local_store() {
    use layerfs_home::disk::paths;
    let h = home("offline-after-snapshot", Way::Push);
    let parked = park(
        &h.home,
        &["store", "move", "s", WORKER],
        "store.move",
        "AfterSnapshot",
    );
    let ended = parked.stop(Kill::Sigint).unwrap();
    assert_eq!(ended.status.code(), Some(130), "{ended:?}");
    std::fs::remove_file(paths::worker_record(&h.home, WORKER)).unwrap();
    call(&h.home, &["store", "remove", "s"]);
    assert!(!paths::store_file(&h.home, "s").exists());
}

#[test]
fn a_late_destination_collision_keeps_the_first_piece_recoverable() {
    use layerfs_home::disk::paths;
    let h = home("late-collision", Way::Push);
    let mut parked = park(
        &h.home,
        &["store", "move", "s", WORKER],
        "store.move",
        "DuringSend",
    );
    let target = paths::store_file(&h.worker.root, "s");
    let partial = target.with_extension("sqlite.incoming");
    assert!(partial.is_file());
    std::fs::write(&target, b"foreign").unwrap();
    parked.go();
    let ended = parked.ended();
    assert_eq!(
        ended.refusal().unwrap().get_text("error"),
        Some("Exists"),
        "{ended:?}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"foreign");
    assert!(partial.is_file());
    std::fs::remove_file(&target).unwrap();
    call(&h.home, &["store", "move", "s", WORKER]);
    assert!(!partial.exists());
    assert_eq!(branch_heads(&h.home, "s/p"), h.heads);
}

/// The source remains authoritative even if staging wrote bytes before
/// reporting a full disk. Retry must clean exactly this operation's copy.
#[test]
fn move_close_failure_keeps_the_source_and_allows_explicit_recovery() {
    use crate::common::{layerfs, run};
    use layerfs_home::disk::paths;
    let h = home("close-full", Way::Pull);
    let source = paths::store_file(&h.worker.root, "s");
    let local = paths::store_file(&h.home, "s");
    let words = ["store", "move", "s", HOST_MACHINE];
    let result = run(layerfs(&h.home, &words).env("LAYERFS_FAIL_MOVE_CLOSE", "1"));
    assert!(!result.status.success());
    assert!(source.is_file() && !local.exists());
    assert!(local.with_extension("sqlite.incoming").is_file());
    assert_eq!(branch_heads(&h.home, "s/p"), h.heads);
    call(&h.home, &words);
    assert!(!source.exists() && local.is_file());
    assert!(!local.with_extension("sqlite.incoming").exists());
    assert_eq!(branch_heads(&h.home, "s/p"), h.heads);
    let data = call(&h.home, &["file", "read", "s/p", "main", "/a.txt"]);
    assert_eq!(data.get_text("text"), Some(TEXT));
}

macro_rules! kind {
    (sigkill) => {
        Kill::Sigkill
    };
    (sigint) => {
        Kill::Sigint
    };
}

macro_rules! cases {
    ($($name:ident: $way:ident, $point:literal, $phase:literal, $coop:expr, $committed:literal => $($kind:ident)+;)*) => {
        $(
            mod $name {
                use super::*;
                $(
                    #[test]
                    fn $kind() {
                        case(Way::$way, $point, $phase, $coop, $committed, kind!($kind));
                    }
                )+
            }
        )*
    };
}

use Coop::{Finishes, Stopped};

// At `AfterRetire` the retire's delete has run: a cooperative stop there
// changes nothing, and the move finishes and answers it moved (B4, S2).
cases! {
    push_after_check: Push, "AfterCheck", "check", Stopped("snapshot"), false => sigkill sigint;
    push_after_snapshot: Push, "AfterSnapshot", "snapshot", Stopped("send"), false => sigkill sigint;
    push_during_send: Push, "DuringSend", "send", Stopped("send"), false => sigkill sigint;
    push_after_send: Push, "AfterSend", "send", Stopped("verify"), false => sigkill sigint;
    push_after_verify: Push, "AfterVerify", "verify", Stopped("install"), false => sigkill sigint;
    push_after_install: Push, "AfterInstall", "install", Stopped("record"), false => sigkill sigint;
    push_before_record: Push, "BeforeRecord", "record", Stopped("record"), false => sigkill sigint;
    push_after_record: Push, "AfterRecord", "retire", Stopped("retire"), true => sigkill sigint;
    push_after_retire: Push, "AfterRetire", "retire", Finishes, true => sigkill sigint;
    pull_after_check: Pull, "AfterCheck", "check", Stopped("snapshot"), false => sigkill sigint;
    pull_after_snapshot: Pull, "AfterSnapshot", "snapshot", Stopped("send"), false => sigkill sigint;
    pull_during_send: Pull, "DuringSend", "send", Stopped("send"), false => sigkill sigint;
    pull_after_send: Pull, "AfterSend", "send", Stopped("verify"), false => sigkill sigint;
    pull_after_verify: Pull, "AfterVerify", "verify", Stopped("install"), false => sigkill sigint;
    pull_after_install: Pull, "AfterInstall", "install", Stopped("record"), false => sigkill sigint;
    pull_before_record: Pull, "BeforeRecord", "record", Stopped("record"), false => sigkill sigint;
    pull_after_record: Pull, "AfterRecord", "retire", Stopped("retire"), true => sigkill sigint;
    pull_after_retire: Pull, "AfterRetire", "retire", Finishes, true => sigkill sigint;
}

#[test]
fn an_unmarked_compaction_cannot_clear_another_runs_history() {
    use layerfs_api::home::{paths, read_record, with_field, write_record};
    use layerfs_home::record::intent::Op;

    let h = home("competing-compact", Way::Pull);
    let mut parked = park(
        &h.home,
        &["store", "compact", "s"],
        "store.compact",
        "BeforeMarker",
    );
    let path = paths::store_record(&h.home, "s");
    let record = read_record(&path).unwrap().unwrap();
    let other = Op::begin("store.compact", "mark", SdkValue::Null).unwrap();
    let history = other.last_op("stopped", 42);
    let record = with_field(record, "last_op", history.clone());
    let record = with_field(record, "op", other.to_record().clone());
    write_record(&path, &record).unwrap();
    parked.go();
    let ended = parked.ended();
    assert!(ended.status.success(), "{ended:?}");
    let after = read_record(&path).unwrap().unwrap();
    assert_eq!(after.get("op"), Some(other.to_record()));
    assert_eq!(after.get("last_op"), Some(&history));
}
