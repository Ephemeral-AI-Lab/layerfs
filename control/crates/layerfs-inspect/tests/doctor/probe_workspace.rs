//! The Workspace probe: every check code (`workspace.listed` both ways,
//! `workspace.root`, `workspace.activity`), the paged list, and the
//! Ephemeral-AI-Lab/layerfs#747 shapes: a list that answers `Busy` or is
//! lost gives `not_checked` with its reason (never `ok`), which makes its
//! Sandbox's rollup `not_checked`; an uncertain outcome gives
//! `workspace.activity` with `no_fix_reason`.
use crate::probe_daemon::fake::{self, home, id, probe_of, recorded, serve, Fake, List};
use layerfs_inspect::doctor::probe::{daemon, workspace};
use layerfs_inspect::doctor::verdict::{Reason, Rollup, Status, Verdict};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::daemon::DaemonPhase;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;
use std::time::Duration;

fn probe(home: &Path, name: &str) -> Verdict {
    probe_of(
        home,
        Kind::Workspace,
        &format!("sb:{name}"),
        None,
        workspace::probe,
    )
}

fn rows(rows: Vec<(i64, &'static str, bool)>) -> Fake {
    Fake {
        list: List::Rows(rows),
        ..Fake::default()
    }
}

fn finding(verdict: &Verdict, check: &str) {
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some(check), "{verdict:?}");
    assert!(verdict.message.is_some(), "{verdict:?}");
    assert!(verdict.remedy.is_none(), "{verdict:?}");
    assert!(verdict.no_fix_reason.is_some(), "{verdict:?}");
}

fn unchecked(verdict: &Verdict, reason: Reason) {
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    assert_eq!(verdict.reason, Some(reason), "{verdict:?}");
    assert_eq!(verdict.check, Some("workspace.listed"), "{verdict:?}");
    assert!(verdict.blocked_by.is_none(), "{verdict:?}");
}

#[test]
fn a_recorded_listed_mounted_idle_workspace_is_ok() {
    let home = home();
    recorded(&home, &id(1), "agent");
    let (_, server) = serve(&home, rows(vec![(1, "idle", true)]));
    assert_eq!(probe(&home, "agent"), Verdict::ok());
    assert_eq!(server.join().unwrap(), 1);
}

#[test]
fn the_whole_list_is_read_over_its_pages() {
    let home = home();
    recorded(&home, &id(33), "last");
    let fake = Fake {
        list: List::Pages,
        ..Fake::default()
    };
    let (_, server) = serve(&home, fake);
    assert_eq!(probe(&home, "last"), Verdict::ok());
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
fn recorded_but_not_listed_and_listed_but_not_recorded_are_workspace_listed() {
    let home = home();
    recorded(&home, &id(9), "gone");
    let fake = Fake {
        list: List::Rows(vec![(3, "idle", true)]),
        sessions: 2,
        ..Fake::default()
    };
    let (_, server) = serve(&home, fake);
    let gone = probe(&home, "gone");
    finding(&gone, "workspace.listed");
    assert_eq!(
        gone.evidence,
        SdkValue::map([
            ("id", SdkValue::text(id(9))),
            ("recorded", SdkValue::Bool(true)),
            ("listed", SdkValue::Bool(false)),
        ])
    );
    // a Workspace its daemon lists that no record names is named by its id
    let stray = probe(&home, &id(3));
    finding(&stray, "workspace.listed");
    assert_eq!(stray.evidence.get("recorded"), Some(&SdkValue::Bool(false)));
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
fn a_held_workspace_whose_root_is_not_mounted_is_workspace_root() {
    let home = home();
    recorded(&home, &id(1), "agent");
    let (_, server) = serve(&home, rows(vec![(1, "idle", false)]));
    let verdict = probe(&home, "agent");
    finding(&verdict, "workspace.root");
    assert_eq!(
        verdict.evidence.get("mounted"),
        Some(&SdkValue::Bool(false))
    );
    server.join().unwrap();
    // a mount being made or removed is not a finding
    for activity in ["binding", "attaching", "closing"] {
        let home = fake::home();
        recorded(&home, &id(1), "agent");
        let (_, server) = serve(&home, rows(vec![(1, activity, false)]));
        assert_eq!(probe(&home, "agent"), Verdict::ok(), "{activity}");
        server.join().unwrap();
    }
}

#[test]
fn an_uncertain_outcome_or_a_local_failure_is_workspace_activity() {
    for activity in ["uncertain", "failed"] {
        let home = home();
        recorded(&home, &id(2), "build");
        let (_, server) = serve(&home, rows(vec![(2, activity, true)]));
        let verdict = probe(&home, "build");
        finding(&verdict, "workspace.activity");
        assert_eq!(
            verdict.evidence,
            SdkValue::map([
                ("id", SdkValue::text(id(2))),
                ("activity", SdkValue::text(activity)),
                ("mounted", SdkValue::Bool(true)),
            ])
        );
        // no call gives up custody (Ephemeral-AI-Lab/layerfs#747)
        let why = verdict.no_fix_reason.as_deref().unwrap();
        let message = verdict.message.as_deref().unwrap();
        assert!(message.contains("retains custody"), "{message}");
        assert!(
            why.contains("inspect its detach outcome before another unmount"),
            "{why}"
        );
        let check = layerfs_inspect::doctor::probe::check_of("workspace.activity").unwrap();
        assert!(check.meaning.contains("#747"));
        server.join().unwrap();
    }
}

#[test]
fn a_list_with_no_verdict_is_not_checked_with_its_reason_never_ok() {
    // Ephemeral-AI-Lab/layerfs#747: a `Busy` or lost list once left the
    // Sandbox `ok`
    for (list, reason, calls) in [
        (List::Busy, Reason::Busy, 1),
        (List::Lost, Reason::Lost, 1),
        (List::LostPage, Reason::Lost, 2),
        (List::Changed, Reason::Lost, 2),
        (List::Unsupported, Reason::Lost, 1),
    ] {
        let home = home();
        recorded(&home, &id(1), "agent");
        let fake = Fake {
            list,
            ..Fake::default()
        };
        let (_, server) = serve(&home, fake);
        let verdict = probe(&home, "agent");
        unchecked(&verdict, reason);
        assert_eq!(server.join().unwrap(), calls, "{reason:?}");
        // the Sandbox is ok and its daemon too: the rollup is `not_checked`
        let mut rollup = Rollup::default();
        for status in [Status::Ok, Status::Ok, verdict.status] {
            rollup.add(status);
        }
        assert_eq!(rollup.status(), Status::NotChecked);
    }
    // a list that does not come back in time
    let home = home();
    recorded(&home, &id(1), "agent");
    let fake = Fake {
        list: List::Stalled,
        ..Fake::default()
    };
    let (_, server) = serve(&home, fake);
    let within = Some(Duration::from_millis(150));
    let verdict = probe_of(&home, Kind::Workspace, "sb:agent", within, workspace::probe);
    unchecked(&verdict, Reason::Timeout);
    server.join().unwrap();
}

#[test]
fn a_daemon_that_does_not_answer_blocks_the_workspace() {
    let home = home();
    recorded(&home, &id(1), "agent");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    fake::keys(&home, &address, vec![51; 32]);
    let verdict = probe(&home, "agent");
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    let by = verdict.blocked_by.unwrap();
    assert_eq!(by.by, Id::new(Kind::Daemon, "sb/s"));
    assert_eq!(by.status, Status::Error);
    assert_eq!(verdict.reason, None);
    // a daemon still starting answers no list: busy
    let home = fake::home();
    recorded(&home, &id(1), "agent");
    let fake = Fake {
        phase: DaemonPhase::Installing,
        ..Fake::default()
    };
    let (_, server) = serve(&home, fake);
    unchecked(&probe(&home, "agent"), Reason::Busy);
    assert_eq!(server.join().unwrap(), 0);
}

#[test]
fn a_failed_store_session_does_not_hide_the_workspace_s_own_finding() {
    // the Ephemeral-AI-Lab/layerfs#747 daemon: its session quarantined, its
    // Workspace uncertain. Each probe answers its own node.
    let home = home();
    recorded(&home, &id(2), "work");
    let fake = Fake {
        session: layerfs_protocol::daemon::StoreSession::Quarantined,
        list: List::Rows(vec![(2, "uncertain", true)]),
        sessions: 2,
        ..Fake::default()
    };
    let (_, server) = serve(&home, fake);
    let daemon = probe_of(&home, Kind::Daemon, "sb/s", None, daemon::probe);
    assert_eq!(daemon.check, Some("daemon.store_session"), "{daemon:?}");
    finding(&probe(&home, "work"), "workspace.activity");
    assert_eq!(server.join().unwrap(), 1);
}

#[test]
fn unreadable_workspace_records_are_not_checked() {
    let home = home();
    let records = layerfs_home::disk::paths::workspace_dir(&home, "sb");
    std::fs::create_dir_all(records.parent().unwrap()).unwrap();
    std::fs::write(&records, b"not a folder").unwrap();
    unchecked(&probe(&home, "agent"), Reason::Lost);
}

#[test]
fn a_mount_that_a_failed_request_stopped_is_workspace_activity() {
    let home = home();
    recorded(&home, &id(4), "agent");
    let fake = Fake {
        list: List::Stopped(4),
        ..Fake::default()
    };
    let (_, server) = serve(&home, fake);
    let verdict = probe(&home, "agent");
    finding(&verdict, "workspace.activity");
    let message = verdict.message.as_deref().unwrap();
    assert!(
        message.contains("it is broken (disk I/O error)"),
        "{message}"
    );
    assert!(
        message.contains("uncommitted changes are lost"),
        "{message}"
    );
    assert_eq!(verdict.evidence.get_text("broken"), Some("disk I/O error"));
    server.join().unwrap();
}

#[test]
fn judge_follows_the_check_order() {
    use workspace::Row;
    let row = |activity: &str, mounted: bool| Row {
        id: id(1),
        activity: activity.to_owned(),
        mounted,
        broken: None,
    };
    // the root before the activity
    let verdict = workspace::judge(&id(1), true, Some(&row("uncertain", false)));
    assert_eq!(verdict.check, Some("workspace.root"));
    // listed before both
    let verdict = workspace::judge(&id(1), false, Some(&row("uncertain", false)));
    assert_eq!(verdict.check, Some("workspace.listed"));
    assert_eq!(
        workspace::judge(&id(1), true, Some(&row("committing", true))),
        Verdict::ok()
    );
    // an unmount that found the failed request leaves the row `closing`
    let kept = Row {
        broken: Some("disk I/O error".into()),
        ..row("closing", false)
    };
    let verdict = workspace::judge(&id(1), true, Some(&kept));
    assert_eq!(verdict.check, Some("workspace.activity"));
}
