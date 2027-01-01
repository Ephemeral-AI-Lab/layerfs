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
    let settled = record("[]").after_mount("shop", 8, (Some(true), false));
    let settled = settled.expect("a running daemon with no entry is recorded");
    assert_eq!(daemons(&settled), r#"[{"store":"shop","workspaces":8}]"#);
    assert!(settled.daemon_of("shop").is_some());
}

#[test]
fn a_mount_settles_only_the_entry_it_added() {
    let entry = r#"[{"store":"shop"}]"#;
    // success records K; a further successful mount changes nothing
    let started = record(entry)
        .after_mount("shop", 4, (Some(true), true))
        .unwrap();
    assert_eq!(daemons(&started), r#"[{"store":"shop","workspaces":4}]"#);
    assert!(started
        .after_mount("shop", 4, (Some(true), false))
        .is_none());
    // refused before placement: the mount that added it drops it
    let dropped = record(entry)
        .after_mount("shop", 4, (Some(false), true))
        .unwrap();
    assert_eq!(daemons(&dropped), "[]");
    // another mount's entry stays; an unknown outcome leaves it
    assert!(record(entry)
        .after_mount("shop", 4, (Some(false), false))
        .is_none());
    assert!(record(entry).after_mount("shop", 4, (None, true)).is_none());
}

#[test]
fn legacy_starting_is_preserved_but_cannot_override_a_confirmed_limit() {
    let legacy = r#"[{"store":"shop","state":"starting","workspaces":4}]"#;
    let prior = record(legacy);
    assert_eq!(daemons(&prior), legacy);
    assert!(prior.after_mount("shop", 4, (Some(false), true)).is_none());
    let updated = record(legacy)
        .after_mount("shop", 8, (Some(true), false))
        .unwrap();
    assert_eq!(
        daemons(&updated),
        r#"[{"store":"shop","state":"starting","workspaces":8}]"#
    );
}

#[test]
fn a_late_pre_placement_refusal_keeps_a_daemon_another_mount_recorded() {
    let pending = record("[]").with_daemon_entry(DaemonEntry::pending("shop"));
    let running = pending.after_mount("shop", 4, (Some(true), false)).unwrap();
    assert_eq!(daemons(&running), r#"[{"store":"shop","workspaces":4}]"#);
    assert!(running
        .after_mount("shop", 4, (Some(false), true))
        .is_none());
}

/// layerfs-project#542: an entry of an earlier build that names the login
/// its last mount dialled (`dials`, retired) reads as it is, settles as any
/// other and keeps that field as read; a settled one with nothing new to say
/// is not written.
#[test]
fn an_entry_with_a_retired_dials_field_settles_as_any_other() {
    let settle = |daemons: &str, runs| {
        (record(daemons).after_mount("shop", 4, (runs, false))).map(|record| self::daemons(&record))
    };
    let old = r#"[{"store":"shop","workspaces":8,"dials":"r1"}]"#;
    assert_eq!(
        settle(old, Some(true)).as_deref(),
        Some(r#"[{"store":"shop","workspaces":4,"dials":"r1"}]"#)
    );
    let settled = r#"[{"store":"shop","workspaces":4,"dials":"r1"}]"#;
    assert_eq!(settle(settled, Some(true)), None);
    assert_eq!(settle(settled, Some(false)), None);
    // a daemon recorded anew, or one settled from an entry that names no
    // login, is written without the retired field
    for daemons in ["[]", r#"[{"store":"shop","state":"starting"}]"#] {
        let written = settle(daemons, Some(true)).unwrap();
        assert!(!written.contains("dials"), "{written}");
    }
}
