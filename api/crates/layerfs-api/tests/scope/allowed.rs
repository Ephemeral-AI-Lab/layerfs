//! The call fixes of the #533 review (group calls): a folder scope bound to
//! its project allows only the calls it covers; `commit.get` pages to the
//! end; `branch.get` and `commit.get` keep 1.1.0's `NoSuch*` codes.
//! `branch_list_pages.rs` has the scoped `branch.list`.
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

fn scope(project: &str, branch: Option<&str>) -> Scope {
    let mut fields = vec![("project", t(project)), ("folder", t("/web"))];
    if let Some(branch) = branch {
        fields.push(("branch", t(branch)));
    }
    Scope::parse(&map(&fields)).unwrap()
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

/// `workspace.mount` with `force` ends the Store's daemon in the Sandbox with
/// every Workspace it serves, whoever mounted them: a scope refuses it before
/// dispatch, with or without a Branch namespace. Without a scope the call
/// passes the guard.
#[test]
fn a_scoped_mount_takes_no_force() {
    let home = tempdir("force");
    home::open(&home).unwrap();
    let given = |force: bool| {
        vec![
            ("project", t("shop/api")),
            ("branch", t("main")),
            ("sandbox", t("mine")),
            ("force", SdkValue::Bool(force)),
        ]
    };
    let mount = layerfs_api::find("workspace.mount").unwrap();
    let scoped = scope("shop/api", Some("agent"));
    for scoped in [&scoped, &scope("shop/api", None)] {
        let refused = scoped.apply(mount, map(&given(true))).unwrap_err();
        assert_eq!(refused.code, "InvalidInput");
        assert!(
            refused.message.contains("out of scope: force"),
            "{refused:?}"
        );
    }
    let applied = scoped.apply(mount, map(&given(false))).unwrap();
    assert_eq!(applied.get_text("branch"), Some("agent.main"));
    let refused = call(&home, Some(&scoped), "workspace.mount", &given(true)).unwrap_err();
    assert!(refused.1.contains("out of scope: force"), "{refused:?}");
    let unscoped = call(&home, None, "workspace.mount", &given(true)).unwrap_err();
    assert!(!unscoped.1.contains("out of scope"), "{unscoped:?}");
    std::fs::remove_dir_all(home).unwrap();
}

/// Records layout 4: a Sandbox is bound to no project, so a scoped
/// Workspace call needs a Workspace of the scope's project: its record
/// names it, or (no record of that name here, a Sandbox on a machine other
/// than the host) the Sandbox runs a daemon of the scope's Store and the
/// call carries the scope's project and Branch namespace for the worker to
/// check (D4). With a namespace the record's Branch is `<namespace>.<name>`.
/// A mount names its project itself.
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
                ("layout", SdkValue::Int(5)),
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
    // Workspace `o` of shop/other in Sandbox `mine`, the others of shop/api:
    // `w` on a Branch of the namespace `agent`, `n` recorded with no Branch
    let records = paths::sandbox_dir(&home, "mine").join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    for (n, name, project, branch) in [
        (1u8, "w", "api", "agent.main"),
        (2, "o", "other", "agent.main"),
        (3, "other", "api", "other"),
        (4, "main", "api", "main"),
        (5, "prefix", "api", "agentx.main"),
        (6, "bare", "api", "agent"),
    ] {
        let id = format!("{n:064x}");
        layerfs_sandbox::record::WorkspaceRecord::mounted(
            id.clone(),
            Some(name),
            (project, "shop"),
            (branch, &format!("/w/{n}")),
            i64::from(n),
        )
        .write(&records.join(format!("{id}.json")))
        .unwrap();
    }
    let id = format!("{:064x}", 7);
    write_record(
        &records.join(format!("{id}.json")),
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("id", t(&id)),
            ("name", t("n")),
            ("project", t("api")),
            ("store", t("shop")),
            ("path", t("/w/7")),
        ]),
    )
    .unwrap();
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
    // every call on a Workspace of the project whose Branch is not in the
    // namespace is refused; a scope with no namespace admits it
    let whole = scope("shop/api", None);
    for name in ["other", "main", "prefix", "bare", "n"] {
        for call_name in [
            "workspace.exec",
            "workspace.commit",
            "workspace.status",
            "workspace.changes",
            "workspace.cancel",
            "workspace.unmount",
        ] {
            let spec = layerfs_api::find(call_name).unwrap();
            let args = map(&[("workspace", t(&format!("mine:{name}")))]);
            let refused = scoped.owns(&home, spec, &args).unwrap_err();
            assert_eq!(
                (refused.code.as_str(), refused.message.as_str()),
                ("InvalidInput", "out of scope: workspace"),
                "{call_name} {name}"
            );
            whole.owns(&home, spec, &args).unwrap();
        }
    }
    // a Workspace recorded by a worker (Sandbox `remote` on machine `box`)
    // is admitted here; the call then carries the scope's project and
    // namespace, which the worker checks against its record before any effect
    for workspace in ["mine:w", "remote:unrecorded"] {
        let ours = map(&[("workspace", t(workspace))]);
        scoped
            .owns(&home, layerfs_api::find("workspace.status").unwrap(), &ours)
            .unwrap();
    }
    for name in [
        "workspace.exec",
        "workspace.commit",
        "workspace.status",
        "workspace.changes",
        "workspace.cancel",
        "workspace.unmount",
    ] {
        let spec = layerfs_api::find(name).unwrap();
        let given = map(&[
            ("workspace", t("remote:unrecorded")),
            ("command", t("true")),
        ]);
        let applied = scoped.apply(spec, given.clone()).unwrap();
        assert_eq!(applied.get_text("in_project"), Some("shop/api"), "{name}");
        assert_eq!(applied.get_text("namespace"), Some("agent"), "{name}");
        let applied = whole.apply(spec, given).unwrap();
        assert_eq!(applied.get_text("in_project"), Some("shop/api"), "{name}");
        assert_eq!(applied.get("namespace"), None, "{name}");
    }
    // only the scope sets them: a caller's are unknown arguments
    for hidden in ["in_project", "namespace"] {
        let given = [("workspace", t("mine:other")), (hidden, t("other"))];
        for by in [None, Some(&scoped)] {
            let refused = call(&home, by, "workspace.status", &given).unwrap_err();
            assert!(
                refused.1.contains(&format!("unknown argument `{hidden}`")),
                "{refused:?}"
            );
        }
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
    let refused = call(
        &home,
        Some(&scoped),
        "workspace.commit",
        &[("workspace", t("mine:other"))],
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

#[test]
fn a_scoped_exec_starts_in_its_folder_or_a_cwd_inside_it() {
    let home = tempdir("exec-cwd");
    home::open(&home).unwrap();
    let exec = layerfs_api::find("workspace.exec").unwrap();
    let scoped = scope("shop/api", Some("agent"));

    // omitted or null `cwd` defaults to the scope folder without rewriting `command`
    let cmd = "pwd; echo 'ok'";
    for given in [
        map(&[("workspace", t("mine:w")), ("command", t(cmd))]),
        map(&[
            ("workspace", t("mine:w")),
            ("command", t(cmd)),
            ("cwd", SdkValue::Null),
        ]),
    ] {
        let applied = scoped.apply(exec, given).unwrap();
        assert_eq!(applied.get_text("cwd"), Some("/web"));
        assert_eq!(applied.get_text("command"), Some(cmd));
        assert_eq!(applied.get_text("in_project"), Some("shop/api"));
        assert_eq!(applied.get_text("namespace"), Some("agent"));
    }

    // a canonical `cwd` inside the scope folder stays as given
    for cwd in ["/web", "/web/src", "/web/src/components"] {
        let applied = scoped
            .apply(
                exec,
                map(&[
                    ("workspace", t("mine:w")),
                    ("command", t("pwd")),
                    ("cwd", t(cwd)),
                ]),
            )
            .unwrap();
        assert_eq!(applied.get_text("cwd"), Some(cwd));
        assert_eq!(applied.get_text("command"), Some("pwd"));
    }

    // an out-of-scope or non-canonical `cwd` is refused before dispatch
    for bad in [
        "/",
        "/other",
        "/webapp",
        "web",
        "web/src",
        "/web/",
        "/web/src/",
        "/web/.",
        "/web/..",
        "/web/../other",
        "",
    ] {
        let refused = scoped
            .apply(
                exec,
                map(&[
                    ("workspace", t("mine:w")),
                    ("command", t("pwd")),
                    ("cwd", t(bad)),
                ]),
            )
            .unwrap_err();
        assert_eq!(refused.code, "InvalidInput", "{bad:?}");
        assert_eq!(refused.message, "out of scope: path", "{bad:?}");

        let refused = call(
            &home,
            Some(&scoped),
            "workspace.exec",
            &[
                ("workspace", t("nosuch:w")),
                ("command", t("pwd")),
                ("cwd", t(bad)),
            ],
        )
        .unwrap_err();
        assert_eq!(
            (refused.0.as_str(), refused.1.as_str()),
            ("InvalidInput", "out of scope: path"),
            "{bad:?}"
        );
    }

    // root folder scope admits `/` and canonical subpaths, and refuses non-canonical forms
    let root_scope = Scope::parse(&map(&[
        ("project", t("shop/api")),
        ("folder", t("/")),
        ("branch", t("agent")),
    ]))
    .unwrap();
    let applied = root_scope
        .apply(
            exec,
            map(&[("workspace", t("mine:w")), ("command", t("pwd"))]),
        )
        .unwrap();
    assert_eq!(applied.get_text("cwd"), Some("/"));
    assert_eq!(applied.get_text("command"), Some("pwd"));
    for cwd in ["/", "/web", "/web/src"] {
        let applied = root_scope
            .apply(
                exec,
                map(&[
                    ("workspace", t("mine:w")),
                    ("command", t("pwd")),
                    ("cwd", t(cwd)),
                ]),
            )
            .unwrap();
        assert_eq!(applied.get_text("cwd"), Some(cwd));
    }
    for bad in ["web", "/web/", ""] {
        let refused = root_scope
            .apply(
                exec,
                map(&[
                    ("workspace", t("mine:w")),
                    ("command", t("pwd")),
                    ("cwd", t(bad)),
                ]),
            )
            .unwrap_err();
        assert_eq!(refused.message, "out of scope: path", "{bad:?}");
    }

    // a scope without a Branch namespace or with quotes in its folder still sets `cwd` cleanly
    let quoted_no_ns =
        Scope::parse(&map(&[("project", t("shop/api")), ("folder", t("/it's"))])).unwrap();
    let applied = quoted_no_ns
        .apply(
            exec,
            map(&[("workspace", t("mine:w")), ("command", t("# comment"))]),
        )
        .unwrap();
    assert_eq!(applied.get_text("cwd"), Some("/it's"));
    assert_eq!(applied.get_text("command"), Some("# comment"));
    assert_eq!(applied.get_text("in_project"), Some("shop/api"));
    assert_eq!(applied.get("namespace"), None);

    std::fs::remove_dir_all(home).unwrap();
}
