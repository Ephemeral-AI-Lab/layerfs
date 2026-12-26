//! Stopping `store.upgrade` (#225 step 4, D2) through the call surface:
//! a per-call stop request (`layerfs_api::Stop`) asked as a phase starts,
//! from the progress event of that phase. In `check`, `convert` or `verify`
//! the call answers `Stopped` with `detail: { phase, committed: false,
//! where: HOST_MACHINE }` and the Store file is unchanged byte for byte (and still
//! upgrades afterwards); asked at `commit` it is no longer read and the call
//! answers `upgraded`.
//!
//! INTEGRATION: needs the engine and control halves (#804 W1, W2); on a
//! build without them it says NOT_RUN and passes.
#[path = "../support/invariants.rs"]
mod invariants;
#[path = "../support/root.rs"]
mod root;
#[path = "../support/upgrade.rs"]
mod upgrade_support;
use invariants::{
    assert_settled_invariants, DoctorCheck, FileCheck, LeftoverScope, MountCheck, SettledExpect,
};
use layerfs_home::names::HOST_MACHINE;
use std::path::Path;
use upgrade_support::*;

fn file(home: &Path) -> Vec<u8> {
    std::fs::read(home.join("store/fx/store.sqlite")).unwrap()
}

/// `store.upgrade fx` with its per-call stop requested as `phase` starts.
fn upgrade_stopped_at(
    home: &Path,
    phase: &str,
) -> (
    Result<layerfs_protocol::sdk::SdkValue, layerfs_protocol::sdk::SdkRefusal>,
    Vec<String>,
) {
    let stop = layerfs_api::Stop::new();
    let args = layerfs_protocol::sdk::SdkValue::map([("store", t("fx")), DETAIL]);
    let mut seen = Vec::new();
    let outcome = layerfs_api::call_with_stop(
        Some(crate::root::root_of(home)),
        "store.upgrade",
        args,
        &mut |event| {
            let started = event
                .get("progress")
                .and_then(|progress| progress.get_text("phase"))
                .map(str::to_owned);
            if let Some(started) = started {
                if started == phase {
                    stop.request();
                }
                seen.push(started);
            }
        },
        &stop,
    );
    (outcome, seen)
}

#[test]
fn a_stop_before_commit_changes_nothing_and_at_commit_the_upgrade_completes() {
    for phase in ["check", "convert", "verify"] {
        let Some(home) = sqlite_fixture_home_from(&format!("stop-{phase}"), "sqlite/v4") else {
            return;
        };
        if !built(&home, "fx") {
            return;
        }
        let before = file(&home);
        let (outcome, seen) = upgrade_stopped_at(&home, phase);
        let refused = outcome.expect_err(phase);
        assert_eq!(refused.code, "Stopped", "{phase}: {refused:?}");
        assert_eq!(refused.detail.get_text("phase"), Some(phase), "{phase}");
        assert_eq!(
            refused.detail.get("committed"),
            Some(&layerfs_protocol::sdk::SdkValue::Bool(false)),
            "{phase}"
        );
        assert_eq!(
            refused.detail.get_text("where"),
            Some(layerfs_home::names::HOST_MACHINE),
            "{phase}"
        );
        assert!(!seen.iter().any(|p| p == "commit"), "{phase}: {seen:?}");
        layerfs_api::close_idle(std::time::Duration::ZERO);
        assert!(file(&home) == before, "{phase}: the file changed");
        for sidecar in ["store.sqlite-wal", "store.sqlite-journal"] {
            let path = home.join("store/fx").join(sidecar);
            let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            assert_eq!(len, 0, "{phase}: {sidecar} left with {len} bytes");
        }
        // the op ended: the Store is outdated, not unresolved, and upgrades
        let got = ok(&home, "store.get", &[("store", t("fx")), with(&["format"])]);
        assert_eq!(got.get_text("state"), Some("ready"), "{phase}: {got:?}");
        assert_eq!(
            got.get("format").and_then(|f| f.get_text("status")),
            Some("outdated")
        );
        assert_settled_invariants(
            &home,
            "fx",
            &SettledExpect {
                call: "store.upgrade",
                phase: Some(phase),
                committed: false,
                machine: Some(HOST_MACHINE),
                retired: None,
                format_status: Some("outdated"),
                branch_heads: None,
                file: Some(FileCheck::NotApplicable(
                    "outdated schema v2 Store before upgrade",
                )),
                mount: MountCheck::NotApplicable("outdated schema v2 Store before upgrade"),
                leftovers: None,
            },
        );
        let (outcome, _) = upgrade_stopped_at(&home, "no such phase");
        assert_eq!(outcome.unwrap().get_text("outcome"), Some("upgraded"));
        assert_settled_invariants(
            &home,
            "fx",
            &SettledExpect {
                call: "store.upgrade",
                phase: None,
                committed: true,
                machine: Some(HOST_MACHINE),
                retired: None,
                format_status: Some("current"),
                branch_heads: None,
                file: Some(FileCheck::Read {
                    project: "fx/lib",
                    branch: "main",
                    path: "/include/lib.h",
                    expected_text: None,
                }),
                mount: MountCheck::Host {
                    project: "fx/lib",
                    from_branch: "main",
                    verify_path: Some("/include/lib.h"),
                    verify_text: None,
                },
                leftovers: Some(LeftoverScope {
                    other_root: None,
                    doctor: DoctorCheck::StoreOnly,
                }),
            },
        );
        layerfs_api::close_idle(std::time::Duration::ZERO);
        let _ = std::fs::remove_dir_all(home.parent().unwrap());
    }
    // at commit the request is no longer read
    let Some(home) = sqlite_fixture_home_from("stop-commit", "sqlite/v4") else {
        return;
    };
    let (outcome, seen) = upgrade_stopped_at(&home, "commit");
    let answer = outcome.expect("a stop at commit is not read");
    assert_eq!(answer.get_text("outcome"), Some("upgraded"), "{answer:?}");
    assert_eq!(seen, ["check", "convert", "verify", "commit"]);
    let got = ok(&home, "store.get", &[("store", t("fx")), with(&["format"])]);
    assert_eq!(
        got.get("format").and_then(|f| f.get_text("status")),
        Some("current")
    );
    matches_manifest(&home, &manifest("sqlite/v4"), false);
    assert_settled_invariants(
        &home,
        "fx",
        &SettledExpect {
            call: "store.upgrade",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: Some("current"),
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "fx/lib",
                branch: "main",
                path: "/include/lib.h",
                expected_text: None,
            }),
            mount: MountCheck::Host {
                project: "fx/lib",
                from_branch: "main",
                verify_path: Some("/include/lib.h"),
                verify_text: None,
            },
            leftovers: Some(LeftoverScope {
                other_root: None,
                doctor: DoctorCheck::StoreOnly,
            }),
        },
    );
    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// B6: a stopped upgrade settles its `op` though another holder keeps the
/// Store's lock for 400 ms as the stop lands. Settling a stop waits the
/// lock's normal bounded time, as any record write does, instead of giving
/// up after 50 ms: the record every other process reads holds no `op` once
/// the call has answered, and its `last_op` says stopped. (This process
/// reads its own stopped `op` as ended either way.)
#[test]
fn a_stop_settles_its_op_while_another_holder_keeps_the_store_lock() {
    use std::time::Duration;
    let Some(home) = sqlite_fixture_home_from("stop-held", "sqlite/v4") else {
        return;
    };
    if !built(&home, "fx") {
        return;
    }
    let stop = layerfs_api::Stop::new();
    let lock = home.join("store/fx/lock");
    let mut holder = None;
    let args = layerfs_protocol::sdk::SdkValue::map([("store", t("fx")), DETAIL]);
    let outcome = layerfs_api::call_with_stop(
        Some(crate::root::root_of(&home)),
        "store.upgrade",
        args,
        &mut |event| {
            let started = event
                .get("progress")
                .and_then(|progress| progress.get_text("phase"));
            if started == Some("convert") && holder.is_none() {
                let held = layerfs_api::home::entity_lock::take(
                    &lock,
                    Duration::from_secs(5),
                    "the test's holder",
                )
                .unwrap();
                stop.request();
                holder = Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(400));
                    drop(held);
                }));
            }
        },
        &stop,
    );
    let refused = outcome.expect_err("a stop in convert");
    assert_eq!(refused.code, "Stopped", "{refused:?}");
    holder.expect("the convert phase was seen").join().unwrap();
    let record = layerfs_api::home::read_record(&home.join("store/fx/record.json"))
        .unwrap()
        .expect("Store fx's record");
    assert_eq!(
        record.get("op"),
        None,
        "the stopped upgrade kept its op: {record:?}"
    );
    assert_eq!(
        record
            .get("last_op")
            .and_then(|last| last.get_text("outcome")),
        Some("stopped"),
        "{record:?}"
    );
    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}
