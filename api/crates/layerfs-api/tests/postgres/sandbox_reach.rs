//! What a `workspace mount` that starts its PostgreSQL Store's daemon says
//! when the server is not one to serve from (#65). Nothing asks the server
//! before the daemon does: a login it refuses and a schema that holds another
//! Store are the mount's `Unavailable`, naming the reason and no login, with
//! no daemon left, and a project the schema does not hold is what the started
//! daemon answers, which then serves the next mount.
//!
//! Real daemons in this host's environment, as `connect_in_use.rs` starts
//! them; it says what they need.
use crate::connect_in_use::{answer, Fixture, SECRET};
use layerfs_home::disk::{self, paths};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::discovery;
use layerfs_sandbox::route::machine::Host;
use postgres::NoTls;

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

#[test]
fn a_server_that_turns_the_daemon_away_is_the_mount_s_refusal() {
    let Some(fixture) = Fixture::new("reach65") else {
        return;
    };
    fixture.environment();
    let refused = |host: &Host, said: &str| {
        let refusal = fixture.place(host, false).map(drop).unwrap_err();
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        assert!(refusal.message.contains(said), "{refusal:?}");
        assert!(!format!("{refusal:?}").contains(SECRET), "{refusal:?}");
        let daemon = discovery::daemon_record(&fixture.folder, "shop").unwrap();
        assert!(daemon.is_none(), "no daemon is left");
    };

    // a login the server took when the Store was connected, and no longer does
    fixture.second_login();
    let host = fixture.host();
    let change = format!("ALTER ROLE {} PASSWORD 'another'", fixture.role.1);
    let mut admin = fixture.role.0.connect(NoTls).unwrap();
    admin.batch_execute(&change).unwrap();
    refused(&host, "cannot reach PostgreSQL Store shop's server at");
    // A second mount makes the same refusal: the login is still refused and no
    // daemon is left. The Store answers a refused login with its generic
    // refused-session words; the login and the address are never named.
    refused(&host, "the server refused the session");

    // a record whose binding is another Store's
    fixture.first_login();
    let path = paths::store_record(&fixture.home, "shop");
    let record = disk::read_record(&path).unwrap().unwrap();
    let Some(SdkValue::Bytes(mut binding)) = record.get("binding").cloned() else {
        panic!("the record holds its binding");
    };
    binding[0] ^= 1;
    let other = disk::with_field(record.clone(), "binding", SdkValue::Bytes(binding));
    disk::write_record(&path, &other).unwrap();
    refused(&fixture.host(), "holds another Store than shop");

    // the Store itself: its daemon starts
    disk::write_record(&path, &record).unwrap();
    let (started, daemon) = fixture.place(&fixture.host(), false).unwrap();
    assert!(started && daemon.alive());
}

#[test]
fn a_project_the_schema_does_not_hold_is_the_daemon_s_answer() {
    let Some(fixture) = Fixture::new("ghost65") else {
        return;
    };
    let _turn = crate::env::env_lock();
    fixture.callable();
    // a project record whose project the schema does not hold
    disk::write_record(
        &paths::project_record(&fixture.home, "shop", "ghost"),
        &SdkValue::map([("name", t("ghost"))]),
    )
    .unwrap();
    let mount = |project: &str| {
        let args = SdkValue::map([
            ("project", t(project)),
            ("branch", t("none")),
            ("host", SdkValue::Bool(true)),
        ]);
        let refusal = answer(&fixture.home, "workspace.mount", args).unwrap_err();
        assert_eq!(refusal.code, "NotFound", "{refusal:?}");
        (
            refusal.detail.get_text("code").map(str::to_owned),
            refusal.message,
        )
    };
    let (code, message) = mount("shop/ghost");
    assert_eq!(code.as_deref(), Some("NoSuchProject"), "{message}");
    assert!(message.contains("ghost"), "{message}");
    let daemon = fixture.daemon();
    assert!(daemon.alive());
    // the next mount is on that daemon: it holds the project, not the Branch
    let (code, message) = mount("shop/api");
    assert_eq!(code.as_deref(), Some("NoSuchBranch"), "{message}");
    assert_eq!(fixture.daemon(), daemon);
}
