//! A CLI uses the build it sits in (one root, builds beside their CLI): the
//! sealed Linux bundle is `<dir of the CLI, links resolved>/../bundle/linux-<arch>/`
//! and the host daemon (macOS) `<dir of the CLI>/layerfs-daemon`; no home,
//! record or cache chooses another. `LAYERFS_BUILD` (a build folder of the
//! same layout, for a program that sits in none) is honoured, and nothing
//! else; a program in a build folder ignores it. One test for the
//! environment, since it sets the process's environment.
#![cfg(unix)]
use layerfs_machine::setup::bundle::{self, FROM_BUILD, FROM_CLI};
use std::fs;
use std::path::{Path, PathBuf};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-bundle-beside-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

/// A build folder at `root`: `bin/layerfs`, `bin/layerfs-daemon` and a
/// sealed `bundle/linux-<arch>/bundle.json`; answers the CLI's path.
fn build_folder(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("layerfs"), "cli").unwrap();
    fs::write(bin.join("layerfs-daemon"), "daemon").unwrap();
    let sealed = root
        .join("bundle")
        .join(format!("linux-{}", std::env::consts::ARCH));
    fs::create_dir_all(&sealed).unwrap();
    fs::write(sealed.join("bundle.json"), r#"{"hash":"abcd"}"#).unwrap();
    bin.join("layerfs")
}

fn arch_folder() -> String {
    format!("linux-{}", std::env::consts::ARCH)
}

#[test]
fn a_build_folder_s_bundle_and_daemon_are_found_beside_its_cli() {
    let root = folder("release");
    let cli = build_folder(&root);
    assert_eq!(
        layerfs_machine::bundle_beside(&cli),
        Some(root.join("bundle").join(arch_folder()))
    );
    assert_eq!(
        layerfs_machine::daemon_beside(&cli),
        Some(root.join("bin").join("layerfs-daemon"))
    );
    // a link to the CLI (`~/.local/bin/layerfs`) is resolved to its build
    let elsewhere = folder("local-bin");
    let link = elsewhere.join("layerfs");
    std::os::unix::fs::symlink(&cli, &link).unwrap();
    assert_eq!(
        layerfs_machine::bundle_beside(&link),
        Some(root.join("bundle").join(arch_folder()))
    );
    assert_eq!(
        layerfs_machine::daemon_beside(&link),
        Some(root.join("bin").join("layerfs-daemon"))
    );
    // a CLI that is not there resolves to nothing
    assert_eq!(
        layerfs_machine::bundle_beside(&elsewhere.join("gone")),
        None
    );
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(elsewhere).unwrap();
}

#[test]
fn a_dsh_style_runtime_folder_in_a_home_works_as_a_build_folder() {
    // `home/runtime/<version>-<sha12>/` as dsh made them: bin/ + bundle/
    let root = folder("dsh-root");
    let build = root.join("home/runtime/2.0.0-0123456789ab");
    let cli = build_folder(&build);
    assert_eq!(
        layerfs_machine::bundle_beside(&cli),
        Some(build.join("bundle").join(arch_folder()))
    );
    assert_eq!(
        layerfs_machine::daemon_beside(&cli),
        Some(build.join("bin").join("layerfs-daemon"))
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_hooks_are_honoured_and_a_missing_bundle_names_where_and_how() {
    let home = folder("home");
    std::env::remove_var("LAYERFS_BUILD");
    // this test's own build folder: its program's folder, links resolved
    let bin = fs::canonicalize(std::env::current_exe().unwrap())
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let beside = bin.parent().unwrap().join("bundle").join(arch_folder());
    assert_eq!(
        layerfs_machine::bundle_place().unwrap(),
        (beside.clone(), FROM_CLI)
    );
    let (daemon, source) = layerfs_machine::host_daemon_place().unwrap();
    assert_eq!(source, bundle::DAEMON_FROM_CLI);
    match cfg!(target_os = "linux") {
        true => assert_eq!(daemon, beside.join("layerfs-daemon")),
        false => assert_eq!(daemon, bin.join("layerfs-daemon")),
    }
    // a home's runtime/ is never read: a build there changes nothing
    build_folder(&home.join("runtime"));
    assert_eq!(layerfs_machine::bundle_place().unwrap().0, beside);
    // no bundle beside this program: Unsupported, naming where and how
    if !beside.join("bundle.json").exists() {
        let refusal = bundle::bundle().unwrap_err();
        assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
        let said = &refusal.message;
        assert!(said.contains(&beside.display().to_string()), "{said}");
        assert!(said.contains("beside its `bin/`"), "{said}");
        assert!(said.contains("tools/linux_bundle.py"), "{said}");
        assert!(!said.contains(".cache"), "{said}");
        assert!(!said.contains("runtime install"), "{said}");
        let missing = format!("bundle:{}", beside.display());
        assert_eq!(
            refusal.detail.get("missing"),
            Some(&layerfs_protocol::sdk::SdkValue::List(vec![
                layerfs_protocol::sdk::SdkValue::text(missing)
            ]))
        );
    }
    // LAYERFS_BUILD names another build folder: its bundle, and its host
    // daemon (macOS `bin/layerfs-daemon`, Linux the bundle's)
    let build = folder("build");
    std::env::set_var("LAYERFS_BUILD", &build);
    let its = build.join("bundle").join(arch_folder());
    assert_eq!(
        layerfs_machine::bundle_place().unwrap(),
        (its.clone(), FROM_BUILD)
    );
    let daemon = match cfg!(target_os = "linux") {
        true => its.join("layerfs-daemon"),
        false => build.join("bin").join("layerfs-daemon"),
    };
    assert_eq!(
        layerfs_machine::host_daemon_place().unwrap(),
        (daemon, FROM_BUILD)
    );
    let refusal = bundle::bundle().unwrap_err();
    assert!(refusal.message.contains("LAYERFS_BUILD"), "{refusal:?}");
    // a CLI that sits in a build folder (a sealed bundle beside it) runs
    // that build: a LAYERFS_BUILD left from an older build is ignored
    // (dsh-layerfs#92); one whose folder holds no sealed bundle (node, a
    // test binary, an unsealed cargo build) still reads it
    let release = folder("release-cli");
    let cli = build_folder(&release);
    assert!(bundle::in_build_folder(&cli));
    assert_eq!(bundle::build_named_for(&cli), None);
    let link = release.join("layerfs-link");
    std::os::unix::fs::symlink(&cli, &link).unwrap();
    assert_eq!(bundle::build_named_for(&link), None);
    let unsealed = folder("unsealed-cli");
    fs::create_dir_all(unsealed.join("bin")).unwrap();
    fs::write(unsealed.join("bin").join("layerfs"), "cli").unwrap();
    let plain = unsealed.join("bin").join("layerfs");
    assert!(!bundle::in_build_folder(&plain));
    assert_eq!(bundle::build_named_for(&plain), Some(build.clone()));
    std::env::remove_var("LAYERFS_BUILD");
    assert_eq!(bundle::build_named_for(&plain), None);
    fs::remove_dir_all(release).unwrap();
    fs::remove_dir_all(unsealed).unwrap();
    fs::remove_dir_all(build).unwrap();
    fs::remove_dir_all(home).unwrap();
}
