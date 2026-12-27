//! Workspace names (#536 C3, call surface 2.0): a mount names its
//! Workspace, by default after its Branch, unique within its Sandbox
//! (`Exists` otherwise, with a `fix`), and every `workspace` call takes
//! `<sandbox>:<name>`; the path form is refused. Run on `native`
//! against a Sandbox folder whose records (layout 4) stand in for a
//! running Sandbox with a daemon of Store `shop`: no daemon runs, so a call
//! that gets past the name reaches the Sandbox and is refused there.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-wsn-{tag}-{}", std::process::id()));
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

/// A home with Sandbox `one` recorded as started on `native`, with a
/// daemon of Store `shop` holding Workspace `dev` of `shop/app` at `/w/1`.
fn home_with_a_named_workspace(tag: &str) -> PathBuf {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    write_record(
        &paths::project_record(&home, "shop", "app"),
        &SdkValue::map([("name", t("app")), ("created", SdkValue::Int(1))]),
    )
    .unwrap();
    // the native machine's record; the daemon a call would launch, never
    // started here, is the test's stand-in (`crate::stand_in_daemon`)
    let native = paths::machine_record(&home, layerfs_home::names::HOST_MACHINE);
    // (a home made without the machine calls has no native record yet)
    let record = read_record(&native).unwrap().unwrap_or_else(|| {
        SdkValue::map([
            ("name", t(layerfs_home::names::HOST_MACHINE)),
            ("platform", t("host")),
        ])
    });
    write_record(&native, &record).unwrap();
    sandbox_one(&home);
    write_record(
        &paths::workspace_dir(&home, "one").join(format!("{}.json", "ab".repeat(32))),
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("id", t(&"ab".repeat(32))),
            ("name", t("dev")),
            ("project", t("app")),
            ("store", t("shop")),
            ("branch", t("lane")),
            ("path", t("/w/1")),
            ("namespace", SdkValue::Int(1)),
            ("created", SdkValue::Int(1)),
        ]),
    )
    .unwrap();
    home
}

/// Sandbox `one`'s home record: started on `native`, with a daemon of
/// Store `shop`.
fn sandbox_one(home: &Path) {
    write_record(
        &paths::sandbox_record(home, "one"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("one")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("one")),
            ("environment", SdkValue::map([("runtime", t("process"))])),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("shop")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();
}

#[test]
fn a_name_is_unique_in_its_sandbox() {
    let _daemon = crate::stand_in_daemon();
    let home = home_with_a_named_workspace("unique");
    let mount = |name: &str| {
        call(
            &home,
            "workspace.mount",
            &[
                ("project", t("shop/app")),
                ("sandbox", t("one")),
                ("branch", t("lane")),
                ("name", t(name)),
            ],
        )
    };
    let (code, message) = mount("dev").unwrap_err();
    assert_eq!(code, "Exists", "{message}");
    assert!(
        message.contains("already has a Workspace named dev"),
        "{message}"
    );
    // another name gets past the check, to the Sandbox itself: its
    // placement reads the stand-in environment record, which names no
    // runtime container
    let (code, message) = mount("other").unwrap_err();
    assert_eq!(code, "InvalidInput", "{message}");
    assert!(message.contains("`container`"), "{message}");
    // a name is a name: not a path, not upper case
    for bad in ["Dev", "a/b", "-x"] {
        let (code, message) = mount(bad).unwrap_err();
        assert_eq!(code, "InvalidInput", "{bad}: {message}");
    }
    std::fs::remove_dir_all(&home).unwrap();
}

/// The `fix` line a refusal carries.
fn fix_of(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> (String, String) {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    let refusal =
        layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {}).unwrap_err();
    let fix = refusal.detail.get_text("fix").unwrap_or("").to_owned();
    (refusal.code, fix)
}

#[test]
fn a_mount_without_a_name_takes_its_branch_s_made_valid() {
    let _daemon = crate::stand_in_daemon();
    let home = home_with_a_named_workspace("default");
    let mount = |branch: &str| {
        fix_of(
            &home,
            "workspace.mount",
            &[
                ("project", t("shop/app")),
                ("sandbox", t("one")),
                ("branch", t(branch)),
            ],
        )
    };
    // `Dev` mounts as `dev`, which is taken: Exists, with a fix naming --name
    let (code, fix) = mount("Dev");
    assert_eq!(code, "Exists");
    assert_eq!(
        fix,
        "layerfs workspace mount shop/app Dev --sandbox one --name dev-2"
    );
    // a Branch that leaves no valid name, and main, are InvalidInput with a fix
    let (code, fix) = mount("__");
    assert_eq!(code, "InvalidInput");
    assert_eq!(
        fix,
        "layerfs workspace mount shop/app __ --sandbox one --name <name>"
    );
    let (code, fix) = mount("main");
    assert_eq!(code, "InvalidInput");
    // a runnable line, no placeholder (RC-A N5)
    assert_eq!(
        fix,
        "layerfs branch fork shop/app work && layerfs workspace mount shop/app work --sandbox one"
    );
    // `Feature/Login` gets past the name check, to the Sandbox itself
    let (code, fix) = mount("Feature/Login");
    assert_eq!((code.as_str(), fix.as_str()), ("InvalidInput", ""));
    std::fs::remove_dir_all(&home).unwrap();
}

/// A taken Workspace name of 63 bytes, the longest (#1653): the `fix`
/// offers one of at most 63 bytes, which gets past the name check.
#[test]
fn a_taken_name_of_63_bytes_is_offered_a_valid_one() {
    let _daemon = crate::stand_in_daemon();
    let home = home_with_a_named_workspace("longest");
    let long = "w".repeat(63);
    write_record(
        &paths::workspace_dir(&home, "one").join(format!("{}.json", "cd".repeat(32))),
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("id", t(&"cd".repeat(32))),
            ("name", t(&long)),
            ("project", t("app")),
            ("store", t("shop")),
            ("branch", t("lane")),
            ("path", t("/w/2")),
            ("namespace", SdkValue::Int(2)),
            ("created", SdkValue::Int(1)),
        ]),
    )
    .unwrap();
    let args = |name: &str| {
        [
            ("project", t("shop/app")),
            ("sandbox", t("one")),
            ("branch", t("lane")),
            ("name", t(name)),
        ]
    };
    let (code, fix) = fix_of(&home, "workspace.mount", &args(&long));
    assert_eq!(code, "Exists", "{fix}");
    let offered = format!("{}-2", "w".repeat(61));
    assert_eq!(
        fix,
        format!("layerfs workspace mount shop/app lane --sandbox one --name {offered}")
    );
    // the name offered gets past the check, to the Sandbox itself
    let (code, message) = call(&home, "workspace.mount", &args(&offered)).unwrap_err();
    assert_eq!(code, "InvalidInput", "{message}");
    assert!(message.contains("`container`"), "{message}");
    // a mount of main in a Sandbox: the fork and mount keep a valid name
    // the call gave, and leave out one no Workspace can have
    let main = |name: &str| {
        let mut args = args(name);
        args[2] = ("branch", t("main"));
        fix_of(&home, "workspace.mount", &args)
    };
    let mounted = "layerfs branch fork shop/app work && layerfs workspace mount shop/app work";
    let (code, fix) = main("w1");
    assert_eq!(code, "InvalidInput", "{fix}");
    assert_eq!(fix, format!("{mounted} --sandbox one --name w1"));
    assert_eq!(main("con").1, format!("{mounted} --sandbox one"));
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn every_workspace_call_takes_the_name_and_refuses_the_path() {
    let _daemon = crate::stand_in_daemon();
    let home = home_with_a_named_workspace("forms");
    for (call_name, extra) in [
        ("workspace.status", vec![]),
        ("workspace.commit", vec![]),
        ("workspace.unmount", vec![]),
        ("workspace.exec", vec![("command", t("true"))]),
    ] {
        let run = |ws: &str| {
            let mut args = vec![("workspace", t(ws))];
            args.extend(extra.iter().cloned());
            call(&home, call_name, &args)
        };
        // the name reaches the Sandbox; the path form is gone (2.0). Its
        // Store's daemon is recorded nowhere, so an unmount closes the
        // record it left (one-root §3.4a) and every other call is refused.
        // On Linux the fixture's record (the macOS `process` runtime) is not
        // one this build reads, so the unmount says so instead
        let answered = run("one:dev");
        if call_name == "workspace.unmount" && cfg!(target_os = "linux") {
            let (code, message) = answered.unwrap_err();
            assert_eq!(code, "InvalidInput", "{call_name}: {message}");
            assert!(message.contains("not one this build reads"), "{message}");
        } else if call_name == "workspace.unmount" {
            assert!(answered.is_ok(), "{call_name}: {answered:?}");
        } else {
            let (code, message) = answered.unwrap_err();
            assert_eq!(code, "NotFound", "{call_name}: {message}");
        }
        let (code, message) = run("one:/w/1").unwrap_err();
        assert_eq!(code, "InvalidInput", "{call_name}: {message}");
        // a name no Workspace record carries is not mounted
        let (code, message) = run("one:nope").unwrap_err();
        assert_eq!(code, "NotFound", "{call_name}: {message}");
        assert!(message.contains("one:nope is not mounted"), "{message}");
        // neither form, or a bad name, is refused before any call
        for bad in ["one", "one:", "one:Dev"] {
            let (code, message) = run(bad).unwrap_err();
            assert_eq!(code, "InvalidInput", "{call_name} {bad}: {message}");
        }
    }
    std::fs::remove_dir_all(&home).unwrap();
}

/// The fix of a mount of `main` forks a Branch no Branch has the name of
/// (RC-4, RV5): `work` when free, else the first free of `work-2`,
/// `work-3`, ... read from the project's Branches.
#[test]
fn a_mount_of_main_forks_an_unused_branch_name() {
    let _daemon = crate::stand_in_daemon();
    let home = tempdir("unused");
    home::open(&home).unwrap();
    let folder = tempdir("unused-folder");
    std::fs::write(folder.join("a.txt"), "a\n").unwrap();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    let project = ("project", t("shop/app"));
    let folder_arg = ("folder", t(&folder.display().to_string()));
    call(&home, "project.init", &[project.clone(), folder_arg]).unwrap();
    sandbox_one(&home);
    let main_fix = || {
        let args = [
            ("project", t("shop/app")),
            ("sandbox", t("one")),
            ("branch", t("main")),
        ];
        fix_of(&home, "workspace.mount", &args).1
    };
    assert_eq!(
        main_fix(),
        "layerfs branch fork shop/app work && layerfs workspace mount shop/app work --sandbox one"
    );
    for name in ["work", "work-2", "workshop"] {
        call(&home, "branch.fork", &[project.clone(), ("name", t(name))]).unwrap();
    }
    assert_eq!(
        main_fix(),
        "layerfs branch fork shop/app work-3 && layerfs workspace mount shop/app work-3 --sandbox one"
    );
    std::fs::remove_dir_all(&home).unwrap();
    let _ = std::fs::remove_dir_all(&folder);
}

/// A `--writeback` mount's suggested commands keep the flag.
#[test]
fn a_writeback_mount_s_fix_keeps_the_flag() {
    let _daemon = crate::stand_in_daemon();
    let home = home_with_a_named_workspace("writeback-fix");
    let mount = |branch: &str| {
        fix_of(
            &home,
            "workspace.mount",
            &[
                ("project", t("shop/app")),
                ("sandbox", t("one")),
                ("branch", t(branch)),
                ("writeback", SdkValue::Bool(true)),
            ],
        )
    };
    let (code, fix) = mount("Dev");
    assert_eq!(code, "Exists");
    assert_eq!(
        fix,
        "layerfs workspace mount shop/app Dev --sandbox one --name dev-2 --writeback"
    );
    let (code, fix) = mount("__");
    assert_eq!(code, "InvalidInput");
    assert_eq!(
        fix,
        "layerfs workspace mount shop/app __ --sandbox one --name <name> --writeback"
    );
    let (code, fix) = mount("main");
    assert_eq!(code, "InvalidInput");
    assert_eq!(
        fix,
        "layerfs branch fork shop/app work && layerfs workspace mount shop/app work --sandbox one --writeback"
    );
    std::fs::remove_dir_all(&home).unwrap();
}
