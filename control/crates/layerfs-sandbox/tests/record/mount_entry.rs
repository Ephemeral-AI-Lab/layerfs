//! The daemon entry a mount leaves in its Sandbox's home record (records
//! layout 5, D6): a daemon that runs is recorded anew when another mount's
//! refusal dropped the entry it found, and only the mount that added an
//! entry drops it on its own refusal.
use layerfs_home::json::{parse, print};
use layerfs_sandbox::record::{DaemonEntry, SandboxRecord};

fn record(daemons: &str) -> SandboxRecord {
    let text = format!(r#"{{"layout":5,"name":"s1","machine":"linux-host","daemons":{daemons}}}"#);
    SandboxRecord::from_record("s1", parse(&text).unwrap())
}

fn daemons(record: &SandboxRecord) -> String {
    print(record.to_record().get("daemons").unwrap())
}

#[test]
fn a_running_daemon_whose_entry_went_meanwhile_is_recorded_again() {
    // A added the entry and B found it (B added nothing); A was refused
    // before placement and dropped it; B's placement started the daemon
    let settled = record("[]").after_mount("shop", 8, (Some(true), false), None);
    let settled = settled.expect("a running daemon with no entry is recorded");
    assert_eq!(daemons(&settled), r#"[{"store":"shop","workspaces":8}]"#);
    assert!(settled.daemon_of("shop").is_some());
}

#[test]
fn a_mount_settles_only_the_entry_it_added() {
    let entry = r#"[{"store":"shop"}]"#;
    // success records K; a further successful mount changes nothing
    let started = record(entry)
        .after_mount("shop", 4, (Some(true), true), None)
        .unwrap();
    assert_eq!(daemons(&started), r#"[{"store":"shop","workspaces":4}]"#);
    assert!(started
        .after_mount("shop", 4, (Some(true), false), None)
        .is_none());
    // refused before placement: the mount that added it drops it
    let dropped = record(entry)
        .after_mount("shop", 4, (Some(false), true), None)
        .unwrap();
    assert_eq!(daemons(&dropped), "[]");
    // another mount's entry stays; an unknown outcome leaves it
    assert!(record(entry)
        .after_mount("shop", 4, (Some(false), false), None)
        .is_none());
    assert!(record(entry)
        .after_mount("shop", 4, (None, true), None)
        .is_none());
}

#[test]
fn legacy_starting_is_preserved_but_cannot_override_a_confirmed_limit() {
    let legacy = r#"[{"store":"shop","state":"starting","workspaces":4}]"#;
    let prior = record(legacy);
    assert_eq!(daemons(&prior), legacy);
    assert!(prior
        .after_mount("shop", 4, (Some(false), true), None)
        .is_none());
    let updated = record(legacy)
        .after_mount("shop", 8, (Some(true), false), None)
        .unwrap();
    assert_eq!(
        daemons(&updated),
        r#"[{"store":"shop","state":"starting","workspaces":8}]"#
    );
}

#[test]
fn a_late_pre_placement_refusal_keeps_a_daemon_another_mount_recorded() {
    let pending = record("[]").with_daemon_entry(DaemonEntry::pending("shop"));
    let running = pending
        .after_mount("shop", 4, (Some(true), false), None)
        .unwrap();
    assert_eq!(daemons(&running), r#"[{"store":"shop","workspaces":4}]"#);
    assert!(running
        .after_mount("shop", 4, (Some(false), true), None)
        .is_none());
}

/// The entry keeps which address and login of a PostgreSQL Store its daemon
/// dials (Ephemeral-AI-Lab/layerfs#1277): the Store's revision of the mount
/// that last succeeded there, and nothing for one that did not say.
#[test]
fn a_mount_records_which_login_its_daemon_dials() {
    let settle = |daemons: &str, runs, dials| {
        (record(daemons).after_mount("shop", 4, (runs, false), dials))
            .map(|record| self::daemons(&record))
    };
    let started = r#"[{"store":"shop","workspaces":4}]"#;
    let first = r#"[{"store":"shop","workspaces":4,"dials":"r1"}]"#;
    let second = r#"[{"store":"shop","workspaces":4,"dials":"r2"}]"#;
    // a daemon started before the change was replaced, or a new one started
    assert_eq!(
        settle(started, Some(true), Some("r1")).as_deref(),
        Some(first)
    );
    assert_eq!(settle("[]", Some(true), Some("r1")).as_deref(), Some(first));
    assert_eq!(
        settle(first, Some(true), Some("r2")).as_deref(),
        Some(second)
    );
    // nothing new to say: no write
    assert_eq!(settle(first, Some(true), Some("r1")), None);
    assert_eq!(settle(first, Some(true), None), None);
    assert_eq!(settle(first, Some(false), Some("r2")), None);
}
