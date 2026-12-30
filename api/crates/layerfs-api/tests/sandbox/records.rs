//! Sandbox records without a running Sandbox (#533 review P1-22, P1-25;
//! #536 §7.1): the built-in machine names are refused as Sandbox names, an
//! incomplete record is broken/missing and its Workspace writes name the
//! create/remove remedies, `sandbox.list` pages by cursor, and a worker
//! replaces a project record
//! left by a removed project of the same name.
use layerfs_api::home::{self, paths, read_record, versioned, write_record};
use layerfs_api::worker;
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-sbr-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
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

/// A Sandbox record as `sandbox.create` leaves it, without an id.
fn unstarted(home: &Path, name: &str) {
    let record = SdkValue::map([
        ("layout", SdkValue::Int(5)),
        ("name", t(name)),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
    ]);
    write_record(&paths::sandbox_record(home, name), &record).unwrap();
}

fn names(listed: &SdkValue) -> Vec<String> {
    match listed.get("items") {
        Some(SdkValue::List(items)) => items
            .iter()
            .map(|i| i.get_text("sandbox").unwrap_or("").to_owned())
            .collect(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn sandbox_records_without_a_sandbox() {
    let home = tempdir("home");
    home::open(&home).unwrap();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    write_record(
        &paths::project_record(&home, "shop", "app"),
        &SdkValue::map([("name", t("app")), ("created", SdkValue::Int(1))]),
    )
    .unwrap();

    // H §7.6: a Sandbox is not named after a built-in machine
    for name in [layerfs_home::names::HOST_MACHINE, "docker"] {
        let (code, message) = call(
            &home,
            "sandbox.create",
            &[
                ("project", t("shop/app")),
                ("name", t(name)),
                ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ],
        )
        .unwrap_err();
        assert_eq!(code, "InvalidInput", "{message}");
    }

    // An incomplete create is broken/missing. Workspace writes name both
    // remedies and do not rewrite the record; removal cleans it up.
    unstarted(&home, "lost");
    let refusal = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "workspace.exec",
        SdkValue::map([("workspace", t("lost:w")), ("command", t("true"))]),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert!(refusal.message.contains("`layerfs sandbox create lost`"));
    assert!(refusal.message.contains("`layerfs sandbox remove lost`"));
    let fix = refusal.detail.get_text("fix").expect("create/remove fix");
    assert!(fix.contains("layerfs sandbox create lost"));
    assert!(fix.contains("layerfs sandbox remove lost"));
    let got = call(&home, "sandbox.get", &[("sandbox", t("lost"))]).unwrap();
    assert_eq!(got.get_text("state"), Some("broken"), "{got:?}");
    assert_eq!(got.get_text("reason"), Some("missing"), "{got:?}");
    assert_eq!(got.get("op"), None, "{got:?}");
    let doc = call(
        &home,
        "sandbox.doctor",
        &[("sandbox", t("lost")), ("detail", SdkValue::Bool(true))],
    )
    .unwrap();
    assert_eq!(doc.get_text("status"), Some("error"), "{doc:?}");
    assert_eq!(doc.get_text("check"), Some("sandbox.runtime"), "{doc:?}");
    assert_eq!(
        doc.get("evidence").and_then(|e| e.get_text("runtime")),
        Some("none_recorded"),
        "{doc:?}"
    );
    assert!(matches!(doc.get("fix"), None | Some(SdkValue::Null)));
    let before = read_record(&paths::sandbox_record(&home, "lost"))
        .unwrap()
        .unwrap();
    assert!(before.get("op").is_none() && before.get("last_op").is_none());
    let removed = call(
        &home,
        "sandbox.remove",
        &[("sandbox", t("lost")), ("detail", SdkValue::Bool(true))],
    )
    .unwrap();
    assert_eq!(removed.get_text("outcome"), Some("already_gone"));
    assert_eq!(removed.get("left"), Some(&SdkValue::List(vec![])));
    assert!(!paths::sandbox_dir(&home, "lost").exists());

    // sandbox.list pages by cursor, which carries its filters
    for name in ["a1", "a2", "a3"] {
        unstarted(&home, name);
    }
    let first = call(&home, "sandbox.list", &[("limit", SdkValue::Int(2))]).unwrap();
    assert_eq!(names(&first), ["a1", "a2"], "{first:?}");
    let cursor = first
        .get_text("next_cursor")
        .expect("a second page")
        .to_owned();
    let second = call(
        &home,
        "sandbox.list",
        &[("limit", SdkValue::Int(2)), ("cursor", t(&cursor))],
    )
    .unwrap();
    assert_eq!(names(&second), ["a3"], "{second:?}");
    assert_eq!(
        second.get("next_cursor"),
        None,
        "the last page has no cursor"
    );
    // a row says its state when not ready
    let rows = match second.get("items") {
        Some(SdkValue::List(rows)) => rows.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(rows[0].get_text("reason"), Some("missing"), "{rows:?}");
    // the cursor carries the filters: another filter is refused
    let (code, message) = call(
        &home,
        "sandbox.list",
        &[("cursor", t(&cursor)), ("machine", t("docker"))],
    )
    .unwrap_err();
    assert_eq!(code, "InvalidInput", "{message}");
    let (code, _) = call(&home, "sandbox.list", &[("cursor", t("bm90IGEgY3Vyc29y"))]).unwrap_err();
    assert_eq!(code, "InvalidInput");
    let (code, _) = call(&home, "sandbox.list", &[("limit", SdkValue::Int(0))]).unwrap_err();
    assert_eq!(code, "InvalidInput");
    // filters: one machine's, one project's
    let none = call(&home, "sandbox.list", &[("machine", t("docker"))]).unwrap();
    assert!(names(&none).is_empty(), "{none:?}");
    // records layout 4: a project's Sandboxes are those with a daemon of
    // its Store, even one still starting; an unstarted one has none
    let none = call(&home, "sandbox.list", &[("project", t("shop/app"))]).unwrap();
    assert!(names(&none).is_empty(), "{none:?}");
    let daemon = SdkValue::map([("store", t("shop")), ("state", t("starting"))]);
    write_record(
        &paths::sandbox_record(&home, "d1"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t("d1")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("daemons", SdkValue::List(vec![daemon])),
        ]),
    )
    .unwrap();
    let of_shop = call(&home, "sandbox.list", &[("project", t("shop/app"))]).unwrap();
    assert_eq!(names(&of_shop), ["d1"]);
    std::fs::remove_dir_all(&home).unwrap();
}

/// A mount must decide from the Sandbox runtime, even if an older caller left
/// a dead create intent (#373/24). Neither refusal may settle that intent.
#[cfg(feature = "machine")]
#[test]
fn mount_leaves_a_legacy_sandbox_intent_alone() {
    use layerfs_home::record::intent::Op;

    let home = tempdir("legacy-mount");
    home::open(&home).unwrap();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    write_record(
        &paths::project_record(&home, "shop", "app"),
        &SdkValue::map([("name", t("app"))]),
    )
    .unwrap();
    let path = paths::sandbox_record(&home, "box");
    let op = Op::begin("sandbox.create", "start", SdkValue::Null)
        .unwrap()
        .unowned()
        .as_uncertain();
    for (id, expected) in [(SdkValue::Null, "Unavailable"), (t("box"), "Unsupported")] {
        let record = SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t("box")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", id),
            ("route", t("nfs")),
            ("op", op.to_record().clone()),
        ]);
        write_record(&path, &record).unwrap();
        let before = std::fs::read(&path).unwrap();
        let (code, message) = call(
            &home,
            "workspace.mount",
            &[
                ("sandbox", t("box")),
                ("project", t("shop/app")),
                ("branch", t("dev")),
                ("writeback", SdkValue::Bool(true)),
            ],
        )
        .unwrap_err();
        assert_eq!(code, expected, "{message}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_worker_replaces_a_removed_project_s_record() {
    let root = tempdir("root");
    let stale = paths::project_record(&root, "shop", "app");
    write_record(
        &stale,
        &SdkValue::map([("name", t("app")), ("created", SdkValue::Int(1))]),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let served = root.clone();
    std::thread::spawn(move || layerfs_api::worker::serve::serve(listener, "s".to_owned(), served));
    let endpoint = worker::Endpoint {
        address,
        secret: "s".to_owned(),
    };
    let fresh = SdkValue::map([("name", t("app")), ("created", SdkValue::Int(2))]);
    // a Workspace status: `sandbox.get`'s own reads write no record
    // (layerfs-project#181)
    let request = SdkValue::map([
        ("op", t("backend.daemon.workspace.status")),
        ("store", t("shop")),
        ("project", t("app")),
        (
            "store_record",
            SdkValue::map([("name", t("shop")), ("kind", t("sqlite"))]),
        ),
        ("project_record", fresh.clone()),
        (layerfs_home::names::HOST_MACHINE, SdkValue::Map(Vec::new())),
        ("more", SdkValue::Map(Vec::new())),
    ]);
    // the call itself fails here (no daemon beside this test); the record
    // was written first
    let _ = worker::call(&endpoint, "sandbox.host", request, &mut |_| {});
    assert_eq!(read_record(&stale).unwrap(), Some(versioned(&fresh)));
    let _ = std::fs::remove_dir_all(root);
}
