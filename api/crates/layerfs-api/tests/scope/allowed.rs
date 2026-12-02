//! The call fixes of the #533 review (group calls): a folder scope bound to
//! its project allows only the calls it covers; `commit.get` pages to the
//! end; `branch.get` and `commit.get` keep 1.1.0's `NoSuch*` codes; a
//! scoped `branch.list` lists its namespace's Branches past every other.
use layerfs_api::home::{self, paths, write_record};
use layerfs_api::Scope;
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-calls-scope-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn map(args: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    )
}

fn call(
    home: &Path,
    scope: Option<&Scope>,
    name: &str,
    args: &[(&str, SdkValue)],
) -> Result<SdkValue, (String, String)> {
    layerfs_api::call_scoped(
        Some(crate::root::root_of(home)),
        scope,
        name,
        map(args),
        &mut |_| {},
        layerfs_api::Client::Rust,
    )
    .map_err(|r| (r.code, r.message))
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, None, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn items(value: &SdkValue) -> Vec<SdkValue> {
    match value.get("items") {
        Some(SdkValue::List(items)) => items.clone(),
        other => panic!("no items: {other:?}"),
    }
}

fn names(value: &SdkValue) -> Vec<String> {
    items(value)
        .iter()
        .map(|i| i.get_text("branch").unwrap().to_owned())
        .collect()
}

fn scope(project: &str, branch: Option<&str>) -> Scope {
    let mut fields = vec![("project", t(project)), ("folder", t("/web"))];
    if let Some(branch) = branch {
        fields.push(("branch", t(branch)));
    }
    Scope::parse(&map(&fields)).unwrap()
}

/// A home with Store `shop` and project `shop/api` Inited from a folder.
fn project() -> (PathBuf, PathBuf) {
    let home = tempdir("home");
    home::open(&home).unwrap();
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "hello\n").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
    (home, folder)
}

#[test]
fn a_scope_names_its_project() {
    let refused = Scope::parse(&map(&[("folder", t("/web"))])).unwrap_err();
    assert_eq!(refused.code, "InvalidInput");
    assert!(refused.message.contains("scope.project"), "{refused:?}");
    let bad = Scope::parse(&map(&[("project", t("api")), ("folder", t("/web"))]));
    assert_eq!(bad.unwrap_err().code, "InvalidInput");
    assert_eq!(scope("shop/api", None).project, "shop/api");
}

#[test]
fn a_scope_refuses_every_call_it_does_not_cover() {
    let home = tempdir("uncovered");
    home::open(&home).unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    let scoped = scope("shop/api", Some("agent"));
    let uncovered: &[(&str, &[(&str, SdkValue)])] = &[
        ("store.remove", &[("store", t("shop"))]),
        ("store.list", &[]),
        (
            "branch.remove",
            &[("project", t("shop/api")), ("branch", t("main"))],
        ),
        ("project.delete", &[("project", t("shop/api"))]),
        (
            "project.hide_path",
            &[("project", t("shop/api")), ("path", t("/web/a"))],
        ),
        ("store.compact", &[("store", t("shop"))]),
        (
            "project.init",
            &[("project", t("shop/x")), ("folder", t("/tmp"))],
        ),
        ("project.list", &[]),
        (
            "backup.restore",
            &[
                ("bucket", t("b")),
                ("file", t("shop")),
                ("store", t("shop")),
            ],
        ),
        ("backup.list", &[]),
        ("sandbox.remove", &[("sandbox", t("s1"))]),
        (
            "sandbox.create",
            &[
                ("name", t("s1")),
                ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ],
        ),
        ("sandbox.list", &[]),
        ("workspace.doctor", &[("workspace", t("sb:agent"))]),
    ];
    for (name, args) in uncovered {
        let spec = layerfs_api::find(name).unwrap();
        // fill the call's required arguments so the table's check passes
        let mut given: Vec<(&str, SdkValue)> = args.to_vec();
        for arg in spec.args.iter().filter(|a| !a.optional) {
            if !given.iter().any(|(n, _)| *n == arg.name) {
                given.push((arg.name, t("x")));
            }
        }
        let refused = call(&home, Some(&scoped), name, &given).unwrap_err();
        assert_eq!(refused.0, "InvalidInput", "{name}: {refused:?}");
        assert!(refused.1.contains("out of scope"), "{name}: {refused:?}");
    }
    #[cfg(feature = "machine")]
    {
        let refused = call(
            &home,
            Some(&scoped),
            "machine.remove",
            &[("machine", t("box"))],
        );
        assert!(refused.unwrap_err().1.contains("out of scope"));
    }
    // the Store is still there: nothing ran
    ok(&home, "store.get", &[("store", t("shop"))]);
    // history stays refused, and another project is out of scope
    let history = call(
        &home,
        Some(&scoped),
        "commit.list",
        &[("project", t("shop/api")), ("branch", t("main"))],
    );
    assert!(history.unwrap_err().1.contains("out of scope: history"));
    let other = call(
        &home,
        Some(&scoped),
        "file.stat",
        &[
            ("project", t("shop/other")),
            ("branch", t("main")),
            ("path", t("/web/a")),
        ],
    );
    assert!(other.unwrap_err().1.contains("out of scope: project"));
    let other = call(
        &home,
        Some(&scoped),
        "branch.list",
        &[("project", t("shop/other"))],
    );
    assert!(other.unwrap_err().1.contains("out of scope: project"));
    std::fs::remove_dir_all(home).unwrap();
}

/// Records layout 4: a Sandbox is bound to no project, so a scoped
/// Workspace call needs a Workspace of the scope's project: its record
/// names it, or (no record of that name here, a Sandbox on a machine other
/// than the host) the Sandbox runs a daemon of the scope's Store and the
/// call carries the scope's project for the worker to check (D4). A mount
/// names its project itself.
#[test]
fn a_scoped_workspace_call_needs_a_workspace_of_its_project() {
    let home = tempdir("sandbox");
    home::open(&home).unwrap();
    for (name, store, machine) in [
        ("mine", "shop", layerfs_home::names::HOST_MACHINE),
        ("theirs", "docs", layerfs_home::names::HOST_MACHINE),
        ("remote", "shop", "box"),
    ] {
        let record = paths::sandbox_record(&home, name);
        write_record(
            &record,
            &SdkValue::map([
                ("layout", SdkValue::Int(4)),
                ("name", t(name)),
                ("machine", t(machine)),
                (
                    "daemons",
                    SdkValue::List(vec![SdkValue::map([
                        ("store", t(store)),
                        ("state", t("started")),
                    ])]),
                ),
            ]),
        )
        .unwrap();
    }
    // Workspace `w` of shop/api and `o` of shop/other in Sandbox `mine`
    let records = paths::sandbox_dir(&home, "mine").join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    for (n, name, project) in [(1u8, "w", "api"), (2, "o", "other")] {
        let id = format!("{n:064x}");
        layerfs_sandbox::record::WorkspaceRecord::mounted(
            id.clone(),
            Some(name),
            (project, "shop"),
            ("main", &format!("/w/{n}")),
            i64::from(n),
        )
        .write(&records.join(format!("{id}.json")))
        .unwrap();
    }
    let scoped = scope("shop/api", Some("agent"));
    for (call_name, args, kind) in [
        (
            "workspace.exec",
            map(&[("workspace", t("theirs:w")), ("command", t("true"))]),
            "workspace",
        ),
        (
            "workspace.status",
            map(&[("workspace", t("theirs:w"))]),
            "workspace",
        ),
        (
            "workspace.status",
            map(&[("workspace", t("mine:o"))]),
            "workspace",
        ),
        // the host machine's Workspace records are this home's
        (
            "workspace.status",
            map(&[("workspace", t("mine:unrecorded"))]),
            "workspace",
        ),
        (
            "workspace.unmount",
            map(&[("workspace", t("nosuch:w"))]),
            "sandbox",
        ),
        (
            "workspace.commit",
            map(&[("workspace", t("no-colon"))]),
            "sandbox",
        ),
        ("workspace.mount", map(&[("sandbox", t("../x"))]), "sandbox"),
    ] {
        let refused = scoped
            .owns(&home, layerfs_api::find(call_name).unwrap(), &args)
            .unwrap_err();
        assert!(
            refused.message.contains(&format!("out of scope: {kind}")),
            "{call_name}: {}",
            refused.message
        );
    }
    // a Workspace recorded by a worker (Sandbox `remote` on machine `box`)
    // is admitted here; the call then carries the scope's project, which
    // the worker checks against its record before any effect
    for workspace in ["mine:w", "remote:unrecorded"] {
        let ours = map(&[("workspace", t(workspace))]);
        scoped
            .owns(&home, layerfs_api::find("workspace.status").unwrap(), &ours)
            .unwrap();
    }
    for name in ["workspace.status", "workspace.commit", "workspace.exec"] {
        let spec = layerfs_api::find(name).unwrap();
        let given = map(&[
            ("workspace", t("remote:unrecorded")),
            ("command", t("true")),
        ]);
        let applied = scoped.apply(spec, given).unwrap();
        assert_eq!(applied.get_text("in_project"), Some("shop/api"), "{name}");
    }
    scoped
        .owns(
            &home,
            layerfs_api::find("workspace.mount").unwrap(),
            &map(&[("sandbox", t("theirs"))]),
        )
        .unwrap();
    // through the call: refused before dispatch
    let refused = call(
        &home,
        Some(&scoped),
        "workspace.status",
        &[("workspace", t("theirs:w"))],
    );
    assert!(refused.unwrap_err().1.contains("out of scope: workspace"));
    // a mount of another project is out of scope, whatever its Sandbox
    let refused = call(
        &home,
        Some(&scoped),
        "workspace.mount",
        &[
            ("project", t("shop/other")),
            ("branch", t("main")),
            ("sandbox", t("mine")),
        ],
    );
    assert!(refused.unwrap_err().1.contains("out of scope: project"));
    std::fs::remove_dir_all(home).unwrap();
}

/// The `next_cursor` of a page: absent from the short form when there is
/// no next page.
fn next_cursor(value: &SdkValue) -> Option<String> {
    value.get_text("next_cursor").map(str::to_owned)
}

#[test]
fn a_scoped_branch_list_pages_its_namespace_past_every_other() {
    let (home, folder) = project();
    let p = || ("project", t("shop/api"));
    // Branches that sort before the namespace fill the first page
    for n in 0..120 {
        ok(
            &home,
            "branch.fork",
            &[p(), ("name", t(&format!("a.{n:03}"))), ("from", t("main"))],
        );
    }
    for name in ["agent.x", "agent.y"] {
        ok(
            &home,
            "branch.fork",
            &[p(), ("name", t(name)), ("from", t("main"))],
        );
    }
    let first = ok(&home, "branch.list", &[p()]);
    assert!(
        !names(&first).iter().any(|n| n.starts_with("agent.")),
        "the namespace is past the first page"
    );
    let scoped = scope("shop/api", Some("agent"));
    let all = call(&home, Some(&scoped), "branch.list", &[p()]).unwrap();
    assert_eq!(names(&all), ["x", "y"]);
    assert_eq!(next_cursor(&all), None);
    let one = call(
        &home,
        Some(&scoped),
        "branch.list",
        &[p(), ("limit", SdkValue::Int(1))],
    )
    .unwrap();
    assert_eq!(names(&one), ["x"]);
    let cursor = next_cursor(&one).expect("a next page");
    let next = call(
        &home,
        Some(&scoped),
        "branch.list",
        &[p(), ("limit", SdkValue::Int(1)), ("cursor", t(&cursor))],
    )
    .unwrap();
    assert_eq!(names(&next), ["y"]);
    assert_eq!(next_cursor(&next), None);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}
