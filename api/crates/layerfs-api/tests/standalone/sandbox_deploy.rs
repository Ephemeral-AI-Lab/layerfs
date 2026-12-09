//! Where a Sandbox's daemon and the sealed Linux bundle are looked for
//! (#533 review P0-4, O16; one root, builds beside their CLI): beside the
//! running program, its links resolved. A `native` Sandbox runs the
//! `layerfs-daemon` beside it on macOS, its bundle's on Linux
//! (`<dir>/../bundle/linux-<arch>/`); a `daemon` an older home's record
//! still holds is ignored, `machine update` takes no `--daemon`, and a
//! missing daemon is refused naming where it was looked for, with no fix.
//! A machine that needs the Linux bundle names `linux-<arch>` beside the
//! program and the tool that seals one. One test, because it sets the
//! process's environment.
#![cfg(feature = "machine")]
#[path = "../support/root.rs"]
mod root;
use layerfs_api::home;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-deploy-{tag}-{}", std::process::id()));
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
fn the_daemon_and_the_linux_bundle_come_from_beside_the_program() {
    std::env::remove_var("LAYERFS_BUNDLE");
    std::env::remove_var("LAYERFS_BUILD");
    let arch = std::env::consts::ARCH;
    // this test's own folder, links resolved: what a CLI's `bin/` is
    let bin = std::fs::canonicalize(std::env::current_exe().unwrap())
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let bundle = bin
        .parent()
        .unwrap()
        .join("bundle")
        .join(format!("linux-{arch}"));
    let expected = match cfg!(target_os = "linux") {
        true => bundle.join("layerfs-daemon"),
        false => bin.join("layerfs-daemon"),
    };
    assert!(
        !expected.exists(),
        "{expected:?} must not be there for this test"
    );

    // a native Sandbox: the daemon beside the program, which is not there
    let home = tempdir("home");
    let folder = tempdir("src");
    home::open(&home).unwrap();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    call(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&folder.display().to_string())),
        ],
    )
    .unwrap();
    // its progress has no `claim`: `start` first, as the create's one
    // phase (V19-8; no image named, so no copy phases come before it)
    let host = layerfs_home::names::HOST_MACHINE;
    let mut events = Vec::new();
    let args = SdkValue::map([("name", t("t")), ("machine", t(host))]);
    let refusal = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "sandbox.create",
        args,
        &mut |event| events.push(event),
    )
    .unwrap_err();
    let phases: Vec<_> = (events.iter())
        .filter_map(|event| {
            let event = event.get("progress")?;
            let phase = event.get_text("phase")?.to_owned();
            Some((phase, event.get_int("done"), event.get_int("total")))
        })
        .collect();
    assert_eq!(
        phases,
        [("start".to_owned(), Some(0), Some(1))],
        "{events:?}"
    );
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    let shown = expected.display().to_string();
    assert!(refusal.message.contains(&shown), "{refusal:?}");
    assert!(
        refusal.message.contains("the build this `layerfs` sits in"),
        "{refusal:?}"
    );
    assert!(!refusal.message.contains("--daemon"), "{refusal:?}");
    assert_eq!(refusal.detail.get_text("fix"), None, "{refusal:?}");
    // nothing was claimed
    assert_eq!(
        call(&home, "sandbox.list", &[]).unwrap().get("items"),
        Some(&SdkValue::List(Vec::new()))
    );

    // machine update takes no daemon
    let other = home.join("other-daemon");
    std::fs::write(&other, "").unwrap();
    let recorded = [
        ("machine", t(host)),
        ("daemon", t(&other.display().to_string())),
    ];
    let (code, message) = call(&home, "machine.update", &recorded).unwrap_err();
    assert_eq!(code, "InvalidInput", "{message}");
    // an older home's record that names a daemon (it is there): ignored
    let record = home::paths::machine_record(&home, host);
    let old = match home::read_record(&record).unwrap() {
        Some(SdkValue::Map(mut fields)) => {
            fields.retain(|(name, _)| name != "daemon");
            fields.push(("daemon".to_owned(), t(&other.display().to_string())));
            SdkValue::Map(fields)
        }
        _ => SdkValue::map([
            ("name", t(host)),
            ("platform", t("host")),
            ("daemon", t(&other.display().to_string())),
        ]),
    };
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    home::write_record(&record, &old).unwrap();
    let create = || {
        let args = SdkValue::map([("name", t("t")), ("machine", t(host))]);
        layerfs_api::call(
            Some(crate::root::root_of(&home)),
            "sandbox.create",
            args,
            &mut |_| {},
        )
        .unwrap_err()
    };
    let refusal = create();
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert!(refusal.message.contains(&shown), "{refusal:?}");
    assert!(
        !refusal.message.contains(&other.display().to_string()),
        "{refusal:?}"
    );
    // LAYERFS_BUILD names another build folder, and the refusal says so
    let hooked = home.join("hooked-build");
    std::env::set_var("LAYERFS_BUILD", &hooked);
    let refusal = create();
    std::env::remove_var("LAYERFS_BUILD");
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    let hooked = match cfg!(target_os = "linux") {
        true => hooked.join("bundle").join(format!("linux-{arch}")),
        false => hooked.join("bin"),
    };
    let named = format!(
        "no LayerFS daemon at {}, in the build folder LAYERFS_BUILD names",
        hooked.join("layerfs-daemon").display()
    );
    assert!(refusal.message.contains(&named), "{refusal:?}");

    // a VM needs the Linux bundle: refused naming linux-<arch> beside the
    // program (or, on a host without the VM's tool, refused for the tool
    // first; on a host lima is not on, in the support table's words)
    let (code, message) = call(
        &home,
        "machine.create",
        &[("name", t("dev")), ("platform", t("lima"))],
    )
    .unwrap_err();
    assert_eq!(code, "Unsupported", "{message}");
    if message.contains("bundle") {
        assert!(message.contains(&bundle.display().to_string()), "{message}");
        assert!(message.contains("tools/linux_bundle.py"), "{message}");
        assert!(message.contains("beside its `bin/`"), "{message}");
    } else if cfg!(target_os = "macos") {
        assert!(
            message.contains("cannot be created on this host"),
            "{message}"
        );
    } else {
        assert_eq!(message, "lima runs on macOS hosts only");
    }
    for dir in [home, folder] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}
