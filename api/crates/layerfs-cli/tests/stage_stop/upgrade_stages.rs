//! `store.upgrade` of the frozen SQLite schema-2 fixture on this host,
//! stopped at each stage boundary: after check, after convert, after verify
//! (past the last stop check before the commit point) and after the COMMIT
//! (the commit point). The stages run inside `layerfs-persistence`'s
//! `upgrade_sqlite` on the call's phase thread, so these boundaries are that
//! crate's (`backend/fault.rs` `stage`), behind the same gate. The Store's
//! format is the truth: schema 4 (`outdated`) before the commit point,
//! current after it, and the answer's `committed` must say which. A kill
//! past the commit point leaves a dead `op` at `commit` that settles by
//! that format (layerfs-project#373 B4): the upgraded Store ends it as the
//! run's success would, with no `last_op`.
use crate::fixture::call;
use crate::gate::{park, park_at, Kill};
use crate::invariants::{
    assert_settled_invariants, DoctorCheck, FileCheck, LeftoverScope, MountCheck, SettledExpect,
};
use layerfs_api::home::{paths, read_record};
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use nix::sys::signal::Signal;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/store-formats/sqlite/v4/store.sqlite"
);
/// The fixture's `history_meta.binding_key`: the record must name it, or
/// the Store's open refuses (read once with `sqlite3`; the fixture is frozen).
const BINDING: &str = "5783dd07143509d9d2abeb956d528d528b66fceb4cfc6f54af390e4a3dd38c66";
/// The fixture's projects.
const PROJECTS: [&str; 2] = ["lib", "web"];

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn private(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A home whose Store `fx` on this host is the fixture: `store create fx`,
/// its record bound to the fixture's binding, the fixture copied over its
/// file, and each project's minimal record.
fn home(tag: &str) -> Home {
    let home = crate::common::tempdir(&format!("stage-up-{tag}-home"));
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "fx"]);
    let store = home.join("store").join("fx");
    let record = std::fs::read_to_string(store.join("record.json")).unwrap();
    let key = r#""binding":{"hex":""#;
    let start = record.find(key).unwrap() + key.len();
    let end = start + record[start..].find('"').unwrap();
    let record = format!("{}{BINDING}{}", &record[..start], &record[end..]);
    std::fs::write(store.join("record.json"), record).unwrap();
    private(&store.join("record.json"), 0o600);
    std::fs::copy(FIXTURE, store.join("store.sqlite")).unwrap();
    private(&store.join("store.sqlite"), 0o600);
    let projects = store.join("project");
    std::fs::create_dir_all(&projects).unwrap();
    private(&projects, 0o700);
    for project in PROJECTS {
        let dir = projects.join(project);
        std::fs::create_dir_all(&dir).unwrap();
        private(&dir, 0o700);
        std::fs::write(dir.join("record.json"), "{\"v\":1}\n").unwrap();
        private(&dir.join("record.json"), 0o600);
    }
    Home(home)
}

/// Store `fx` settled: before the commit point schema 4 (`outdated`, its
/// files not read by this build), after it current with `fx/lib` readable
/// and mountable; `last_op` names `phase`, or is clear.
fn settled<'a>(
    phase: Option<&'a str>,
    committed: bool,
    leftovers: Option<LeftoverScope<'static>>,
) -> SettledExpect<'a> {
    let (format_status, file, mount) = if committed {
        (
            "current",
            FileCheck::Read {
                project: "fx/lib",
                branch: "main",
                path: "/include/lib.h",
                expected_text: None,
            },
            MountCheck::Host {
                project: "fx/lib",
                from_branch: "main",
                verify_path: Some("/include/lib.h"),
                verify_text: None,
            },
        )
    } else {
        (
            "outdated",
            FileCheck::NotApplicable("outdated schema v4 Store before upgrade"),
            MountCheck::NotApplicable("outdated schema v4 Store before upgrade"),
        )
    };
    SettledExpect {
        call: "store.upgrade",
        phase,
        committed,
        machine: Some(HOST_MACHINE),
        retired: None,
        format_status: Some(format_status),
        branch_heads: None,
        file: Some(file),
        mount,
        leftovers,
    }
}

/// What a cooperative stop at a boundary answers.
#[derive(Clone, Copy, Debug)]
enum Coop {
    /// `Stopped` with `committed: false`, in one of these phases, the
    /// answer and `last_op` naming the same one.
    Stopped(&'static [&'static str]),
    /// Past the last stop check before the COMMIT: the upgrade commits and
    /// says so (S2), as a success or a `Stopped` with `committed: true`.
    Finishes,
}

/// One case: `store upgrade fx` parked at `point` and stopped by `how`. A
/// `SIGKILL` leaves the Store before the commit point unless `committed`,
/// and its dead `op` names `phase` until a call settles it: into
/// `last_op` before the commit point, as the success it was past it (B4).
fn case(point: &str, phase: &str, committed: bool, coop: Coop, how: Kill) {
    if !Path::new(FIXTURE).exists() {
        crate::invariants::not_run(&format!("{FIXTURE} is missing"));
        return;
    }
    let tag = format!("{point}-{how:?}").to_lowercase();
    let h = home(&tag);
    let parked = park(&h.0, &["store", "upgrade", "fx"], "store.upgrade", point);
    let mut committed = committed;
    let mut landed = Some(phase.to_owned());
    match parked.stop(how) {
        None => {
            // I3: the dead `op` names the stage it was in
            let record = read_record(&paths::store_record(&h.0, "fx"))
                .unwrap()
                .expect("Store fx's record");
            let op = record
                .get("op")
                .unwrap_or_else(|| panic!("{point}: {record:?}"));
            assert_eq!(op.get_text("name"), Some("store.upgrade"), "{record:?}");
            assert_eq!(op.get_text("phase"), Some(phase), "{record:?}");
            if committed {
                landed = None;
            }
        }
        Some(ended) => {
            let code = ended.status.code();
            let refusal = ended.refusal();
            match coop {
                Coop::Stopped(phases) => {
                    // I7
                    assert_eq!(code, Some(130), "{point}: {ended:?}");
                    let refusal = refusal.unwrap_or_else(|| panic!("{point}: {ended:?}"));
                    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
                    let detail = refusal.get("detail").cloned().unwrap_or_default();
                    let said = detail.get_text("phase").unwrap_or_default().to_owned();
                    assert!(phases.contains(&said.as_str()), "{point}: {refusal:?}");
                    assert_eq!(
                        detail.get("committed"),
                        Some(&SdkValue::Bool(false)),
                        "{refusal:?}"
                    );
                    assert_eq!(detail.get_text("where"), Some(HOST_MACHINE), "{refusal:?}");
                    committed = false;
                    landed = Some(said);
                }
                Coop::Finishes => {
                    if code == Some(0) {
                        landed = None;
                    } else {
                        assert_eq!(code, Some(130), "{point}: {ended:?}");
                        let refusal = refusal.unwrap_or_else(|| panic!("{point}: {ended:?}"));
                        assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
                        let detail = refusal.get("detail").cloned().unwrap_or_default();
                        assert_eq!(
                            detail.get("committed"),
                            Some(&SdkValue::Bool(true)),
                            "{refusal:?}"
                        );
                        landed = detail.get_text("phase").map(str::to_owned);
                    }
                    committed = true;
                }
            }
        }
    }
    // I1–I3: usable at once, wholly old or wholly upgraded as the answer
    // (or, after a kill, the boundary) says, `last_op` naming the phase
    assert_settled_invariants(&h.0, "fx", &settled(landed.as_deref(), committed, None));
    // I4: the upgrade again does the work, or answers `current`
    let again = call(&h.0, &["store", "upgrade", "fx"]);
    let outcome = if committed { "current" } else { "upgraded" };
    assert_eq!(
        again.get_text("outcome"),
        Some(outcome),
        "{point}: {again:?}"
    );
    // I5: the next maintenance call leaves nothing
    call(&h.0, &["store", "compact", "fx"]);
    let clean = LeftoverScope {
        other_root: None,
        doctor: DoctorCheck::StoreOnly,
    };
    assert_settled_invariants(&h.0, "fx", &settled(None, true, Some(clean)));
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
    ($($name:ident: $point:literal, $phase:literal, $committed:literal, $coop:expr => $($kind:ident)+;)*) => {
        $(
            mod $name {
                use super::*;
                $(
                    #[test]
                    fn $kind() {
                        case($point, $phase, $committed, $coop, kind!($kind));
                    }
                )+
            }
        )*
    };
}

use Coop::{Finishes, Stopped};

// No SIGKILL case before the commit point: on a Store still of schema 2,
// `store get` and `project list` leave the dead upgrade `op` in the record
// until a write call settles it (`branch list` does), and whether read
// calls may settle is an open owner decision (layerfs-project#373). The
// cooperative stops before the commit point are listed.
cases! {
    upgrade_after_check: "AfterCheck", "check", false, Stopped(&["check"]) => sigint;
    upgrade_after_convert: "AfterConvert", "convert", false, Stopped(&["convert", "verify"]) => sigint;
    upgrade_after_verify: "AfterVerify", "verify", false, Finishes => sigint;
    upgrade_after_commit: "AfterCommit", "commit", true, Finishes => sigkill sigint;
}

/// B5 (S2): a stop raised past the last stop check before the COMMIT
/// (`SIGINT` after verify) does not freeze the phase the record names. The
/// upgrade commits, its `op` follows it to `commit`, and a `SIGKILL` right
/// after the COMMIT leaves a dead `op` at `commit` that settles as the
/// success it was, with no `last_op` (layerfs-project#373 B4).
#[test]
fn a_stop_past_the_last_check_keeps_the_recorded_phase_moving() {
    if !Path::new(FIXTURE).exists() {
        crate::invariants::not_run(&format!("{FIXTURE} is missing"));
        return;
    }
    let h = home("b5");
    let mut parked = park_at(
        &h.0,
        &["store", "upgrade", "fx"],
        "store.upgrade",
        &["AfterVerify", "AfterCommit"],
    );
    parked.signal_then_park(Signal::SIGINT, "AfterCommit");
    parked.sigkill();
    let record = read_record(&paths::store_record(&h.0, "fx"))
        .unwrap()
        .expect("Store fx's record");
    let op = record.get("op").unwrap_or_else(|| panic!("{record:?}"));
    assert_eq!(op.get_text("name"), Some("store.upgrade"), "{record:?}");
    assert_eq!(
        op.get_text("phase"),
        Some("commit"),
        "the recorded phase stopped at the stop: {record:?}"
    );
    assert_settled_invariants(&h.0, "fx", &settled(None, true, None));
    let again = call(&h.0, &["store", "upgrade", "fx"]);
    assert_eq!(again.get_text("outcome"), Some("current"), "{again:?}");
}
