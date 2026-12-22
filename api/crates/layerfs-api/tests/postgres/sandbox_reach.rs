//! #65: the reach check of a `workspace mount` that starts its Store's
//! daemon in a PostgreSQL Sandbox (records layout 4: a Sandbox is bound to
//! no project, so the check runs at the mount, not at `sandbox create`)
//! reads the schema's binding and finds the project on one host session,
//! before anything starts: a project the schema does not hold is
//! `NoSuchProject`, and a record whose binding is another Store's is
//! `Unavailable`. Needs
//! LAYERFS_TEST_PG_URL (a server URL with its user and no password, to a
//! database with no `layerfs` schema; the test leaves one behind) and
//! LAYERFS_TEST_PG_PASSWORD (the Store's password); without them the
//! test says so and passes.
#![cfg(feature = "machine")]
use layerfs_api::home::{self, paths};
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-pgreach-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

#[test]
fn the_reach_check_finds_the_binding_and_the_project_on_one_session() {
    let (Ok(url), Ok(_)) = (
        std::env::var("LAYERFS_TEST_PG_URL"),
        std::env::var("LAYERFS_TEST_PG_PASSWORD"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_PG_URL / LAYERFS_TEST_PG_PASSWORD unset");
        return;
    };
    let home = tempdir("home");
    home::open(&home).unwrap();
    let (scheme, rest) = url.split_once("://").unwrap();
    let (user, address) = rest.split_once('@').unwrap();
    let password = std::env::var("LAYERFS_TEST_PG_PASSWORD").unwrap();
    call(
        &home,
        "store.connect",
        &[
            ("store", t("pg")),
            ("url", t(&format!("{scheme}://{address}"))),
            ("user", t(user)),
            ("password", t(&password)),
        ],
    )
    .unwrap();
    // its Sandboxes run on `native` once it is attached, like any machine
    call(
        &home,
        "store.attach",
        &[
            ("store", t("pg")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    )
    .unwrap();
    // Sandbox g1 on `native` as records layout 4 keeps it: an environment
    // running no daemon, so a mount there starts its Store's
    let sandbox = paths::sandbox_record(&home, "g1");
    home::write_record(
        &sandbox,
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("layout", SdkValue::Int(4)),
            ("name", t("g1")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("g1")),
            ("created", SdkValue::Int(1)),
            ("route", t("fuse")),
            ("daemons", SdkValue::List(Vec::new())),
        ]),
    )
    .unwrap();
    let before = std::fs::read(&sandbox).unwrap();
    let names = || {
        let mut names: Vec<_> = std::fs::read_dir(paths::sandbox_dir(&home, "g1"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            // the entity lock every call on the Sandbox takes, not a start
            .filter(|name| name != "lock")
            .collect();
        names.sort();
        names
    };
    let held = names();
    let mount = [
        ("project", t("pg/ghost")),
        ("branch", t("dev")),
        ("sandbox", t("g1")),
    ];
    // a project record whose project the schema does not hold
    home::write_record(
        &paths::project_record(&home, "pg", "ghost"),
        &SdkValue::map([("name", t("ghost"))]),
    )
    .unwrap();
    let (code, message) = call(&home, "workspace.mount", &mount).unwrap_err();
    assert_eq!(code, "NotFound", "{message}");
    assert_eq!(
        message, "no project ghost in the PostgreSQL Store's schema layerfs",
        "{message}"
    );
    let nothing_started = || {
        assert_eq!(
            std::fs::read(&sandbox).unwrap(),
            before,
            "the Sandbox's record"
        );
        assert!(!paths::workspace_dir(&home, "g1").exists(), "no Workspace");
        assert_eq!(names(), held, "nothing made in the Sandbox's folder");
    };
    nothing_started();

    // the same server under a record whose binding is another Store's
    let path = paths::store_record(&home, "pg");
    let record = home::read_record(&path).unwrap().unwrap();
    let Some(SdkValue::Bytes(mut binding)) = record.get("binding").cloned() else {
        panic!("the record holds its binding");
    };
    binding[0] ^= 1;
    home::write_record(
        &path,
        &home::with_field(record, "binding", SdkValue::Bytes(binding)),
    )
    .unwrap();
    let (code, message) = call(&home, "workspace.mount", &mount).unwrap_err();
    assert_eq!(code, "Unavailable", "{message}");
    assert!(message.contains("holds another Store than pg"), "{message}");
    nothing_started();
}
