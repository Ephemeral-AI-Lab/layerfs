//! `lost` is reachable (layerfs-project#113, compute-plane 2.0 P-1, §8;
//! records layout 4): a Sandbox whose Store daemon is killed behind
//! control's back, a Workspace mounted on it, reads `broken` `lost` in
//! `sandbox.get`, and `sandbox.remove --force` clears it. The live half needs the
//! native daemon of the build folder LAYERFS_BUILD names; without it, it
//! says NOT_RUN.
use layerfs_api::home::{self, paths};
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-lost-{tag}-{}", std::process::id()));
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

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

#[test]
fn a_sandbox_killed_behind_controls_back_is_lost_until_removed() {
    let Some(_daemon) = crate::live_daemon() else {
        eprintln!("NOT_RUN: LAYERFS_BUILD unset, no live Sandbox");
        return;
    };
    let home = tempdir("home");
    home::open(&home).unwrap();
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "lost\n").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    let folder_text = folder.display().to_string();
    ok(
        &home,
        "project.init",
        &[("project", t("shop/api")), ("folder", t(&folder_text))],
    );
    ok(
        &home,
        "branch.fork",
        &[
            ("project", t("shop/api")),
            ("name", t("dev")),
            ("from", t("main")),
        ],
    );
    let made = ok(
        &home,
        "sandbox.create",
        &[
            ("name", t("s1")),
            ("detail", SdkValue::Bool(true)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );
    assert_eq!(made.get_text("state"), Some("ready"));
    let get = [("sandbox", t("s1")), ("detail", SdkValue::Bool(true))];
    let got = ok(&home, "sandbox.get", &get);
    assert_eq!(got.get_text("state"), Some("ready"), "{got:?}");
    // a mount starts the Store's daemon in it
    ok(
        &home,
        "workspace.mount",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("sandbox", t("s1")),
            ("name", t("w")),
        ],
    );

    // The daemon may share a process group. Kill only its recorded PID.
    let daemon = paths::sandbox_dir(&home, "s1").join("daemon/shop/record.json");
    let record = home::read_record(&daemon).unwrap().unwrap();
    let pid = record.get_int("pid").unwrap();
    let killed = std::process::Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    let got = loop {
        let got = ok(&home, "sandbox.get", &get);
        // SIGKILL can close an in-flight connection before the process exits.
        // The read is unknown until a later observation can prove death.
        if !matches!(got.get_text("state"), Some("ready" | "unknown")) || Instant::now() >= deadline
        {
            break got;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(got.get_text("state"), Some("broken"), "{got:?}");
    assert_eq!(got.get_text("reason"), Some("lost"), "{got:?}");
    // the records-only list does not retain the live read's lost reason
    let listed = ok(&home, "sandbox.list", &[("detail", SdkValue::Bool(true))]);
    let row = listed
        .get("items")
        .and_then(|items| match items {
            SdkValue::List(items) => items
                .iter()
                .find(|row| row.get_text("sandbox") == Some("s1")),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{listed:?}"));
    assert_eq!(row.get_text("state"), Some("ready"), "{listed:?}");
    assert_eq!(row.get("reason"), Some(&SdkValue::Null), "{listed:?}");

    // remove clears it, its dead Workspace with it: the record goes and
    // the name is free
    let forced = [
        ("sandbox", t("s1")),
        ("force", SdkValue::Bool(true)),
        ("detail", SdkValue::Bool(true)),
    ];
    let closed = ok(&home, "sandbox.remove", &forced);
    assert!(closed.get_text("outcome").is_some(), "{closed:?}");
    assert_eq!(
        call(&home, "sandbox.get", &[("sandbox", t("s1"))])
            .unwrap_err()
            .0,
        "NotFound"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&folder);
}
