//! The daemon entry a mount leaves in its Sandbox's home record (records
//! layout 4, D6): a daemon that runs is recorded `started`, recorded anew
//! when another mount's refusal dropped the `starting` entry it found, and
//! only the mount that wrote `starting` drops it on its own refusal.
use layerfs_home::json::{parse, print};
use layerfs_sandbox::record::SandboxRecord;

fn record(daemons: &str) -> SandboxRecord {
    let text = format!(r#"{{"layout":4,"name":"s1","machine":"linux-host","daemons":{daemons}}}"#);
    SandboxRecord::from_record("s1", parse(&text).unwrap())
}

fn daemons(record: &SandboxRecord) -> String {
    print(record.to_record().get("daemons").unwrap())
}

#[test]
fn a_running_daemon_whose_entry_went_meanwhile_is_recorded_again() {
    // A wrote `starting` and B found it (B added nothing); A was refused
    // before placement and dropped it; B's placement started the daemon
    let settled = record("[]").after_mount("shop", 8, (Some(true), false));
    let settled = settled.expect("a running daemon with no entry is recorded");
    assert_eq!(
        daemons(&settled),
        r#"[{"store":"shop","workspaces":8,"state":"started"}]"#
    );
    assert!(settled.daemon_of("shop").is_some());
}

#[test]
fn a_mount_settles_only_its_own_starting_entry() {
    let starting = r#"[{"store":"shop","workspaces":4,"state":"starting"}]"#;
    // answered: started
    let started = record(starting)
        .after_mount("shop", 4, (Some(true), true))
        .unwrap();
    assert_eq!(
        daemons(&started),
        r#"[{"store":"shop","workspaces":4,"state":"started"}]"#
    );
    // refused before placement: the mount that added it drops it
    let dropped = record(starting)
        .after_mount("shop", 4, (Some(false), true))
        .unwrap();
    assert_eq!(daemons(&dropped), "[]");
    // another mount's entry stays; an unknown outcome leaves it starting
    assert!(record(starting)
        .after_mount("shop", 4, (Some(false), false))
        .is_none());
    assert!(record(starting)
        .after_mount("shop", 4, (None, true))
        .is_none());
    // a started entry is left as it is
    let started = r#"[{"store":"shop","workspaces":4,"state":"started"}]"#;
    assert!(record(started)
        .after_mount("shop", 4, (Some(true), false))
        .is_none());
}
