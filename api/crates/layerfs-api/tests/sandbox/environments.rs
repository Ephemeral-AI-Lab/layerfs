//! Records layout 4 (host-mode Phases A and B): a Sandbox is an
//! environment bound to no project, and a `workspace mount` names the
//! project whose Store's daemon it starts there. Every check below is
//! made by the mount before any effect, from records alone: nothing runs,
//! no daemon is started and no record changes.
//!
//! - a PostgreSQL Store not attached to the Sandbox's machine, and a sqlite
//!   Store on another machine, refuse the mount;
//! - `--writeback` on a Sandbox that serves Workspaces over NFS is
//!   `Unsupported` (Phase B);
//! - a Sandbox of an earlier build (layout 3) is refused with its fix;
//! - K (`--workspaces`) is 1 to 256 on `sandbox create` and `machine
//!   update`, and `machine update` records it (Phase B).
#![cfg(feature = "machine")]
use layerfs_api::home::{self, paths};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-sbenv-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, SdkRefusal> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
}

fn refused(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkRefusal {
    call(home, name, args).expect_err(name)
}

/// A home with Store `pg` (PostgreSQL, attached to no machine), Store
/// `shop` (sqlite, on this host's machine), a project `app` in each, and
/// docker machine `box` (nothing runs).
fn home_with_stores(tag: &str) -> PathBuf {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    call(&home, "machine.list", &[]).unwrap();
    layerfs_store::backend::postgresql::login::save(&home, "pg", "not-a-real-password").unwrap();
    let records = [
        (
            paths::store_record(&home, "pg"),
            SdkValue::map([
                ("name", t("pg")),
                ("kind", t("postgresql")),
                ("url", t("postgres://127.0.0.1:1/db")),
                ("user", t("u")),
            ]),
        ),
        (
            paths::store_record(&home, "shop"),
            SdkValue::map([
                ("name", t("shop")),
                ("kind", t("sqlite")),
                ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ]),
        ),
        (
            paths::project_record(&home, "pg", "app"),
            SdkValue::map([("name", t("app"))]),
        ),
        (
            paths::project_record(&home, "shop", "app"),
            SdkValue::map([("name", t("app"))]),
        ),
        (
            paths::machine_record(&home, "box"),
            SdkValue::map([
                ("name", t("box")),
                ("platform", t("docker")),
                ("vm_name", t("layerfs-00000000-box")),
            ]),
        ),
    ];
    for (path, value) in records {
        home::write_record(&path, &value).unwrap();
    }
    home
}

/// Sandbox `name` on `machine` as records layout 4 keeps it: an environment
/// running no daemon, serving its Workspaces over `route`.
fn environment(home: &Path, name: &str, machine: &str, route: &str) -> PathBuf {
    let record = paths::sandbox_record(home, name);
    home::write_record(
        &record,
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("layout", SdkValue::Int(4)),
            ("name", t(name)),
            ("machine", t(machine)),
            ("id", t(name)),
            ("created", SdkValue::Int(1)),
            ("route", t(route)),
            ("daemons", SdkValue::List(Vec::new())),
        ]),
    )
    .unwrap();
    record
}

fn mount(sandbox: &str, project: &str, writeback: bool) -> Vec<(&'static str, SdkValue)> {
    let mut args = vec![
        ("project", t(project)),
        ("branch", t("dev")),
        ("sandbox", t(sandbox)),
    ];
    if writeback {
        args.push(("writeback", SdkValue::Bool(true)));
    }
    args
}

/// What a refused mount must leave: the Sandbox's record byte for byte, and
/// no Workspace record.
fn unchanged(home: &Path, sandbox: &str, record: &Path, before: &[u8]) {
    assert_eq!(std::fs::read(record).unwrap(), before, "{sandbox}");
    assert!(!paths::workspace_dir(home, sandbox).exists(), "{sandbox}");
}

#[test]
fn a_mount_refuses_where_its_store_s_daemon_cannot_run_before_any_effect() {
    let home = home_with_stores("placement");
    let record = environment(&home, "s1", "box", "fuse");
    let before = std::fs::read(&record).unwrap();
    // a PostgreSQL Store's daemon runs only on a machine attached to it
    let held = refused(&home, "workspace.mount", &mount("s1", "pg/app", false));
    assert_eq!(held.code, "InvalidInput", "{held:?}");
    assert_eq!(
        held.message,
        "machine box is not attached to PostgreSQL Store pg"
    );
    assert_eq!(
        held.detail.get_text("fix"),
        Some("layerfs store attach pg --machine box")
    );
    unchanged(&home, "s1", &record, &before);
    // a sqlite Store's only on the machine that holds its file
    let held = refused(&home, "workspace.mount", &mount("s1", "shop/app", false));
    assert_eq!(held.code, "Unsupported", "{held:?}");
    let host = layerfs_home::names::HOST_MACHINE;
    assert!(
        held.message
            .starts_with(&format!("Store shop is on machine {host};")),
        "{held:?}"
    );
    unchanged(&home, "s1", &record, &before);
    // a Store with no daemon recorded anywhere is not in use
    call(&home, "store.get", &[("store", t("shop"))]).unwrap();
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_writeback_mount_where_workspaces_are_served_over_nfs_is_unsupported() {
    let home = home_with_stores("writeback");
    let host = layerfs_home::names::HOST_MACHINE;
    let record = environment(&home, "s2", host, "nfs");
    let before = std::fs::read(&record).unwrap();
    let held = refused(&home, "workspace.mount", &mount("s2", "shop/app", true));
    assert_eq!(held.code, "Unsupported", "{held:?}");
    assert!(
        held.message.contains("NFS") && held.message.contains("without --writeback"),
        "{held:?}"
    );
    unchanged(&home, "s2", &record, &before);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_sandbox_of_an_earlier_build_is_refused_with_its_fix() {
    let home = home_with_stores("layout-3");
    // layout 3: one project and its one daemon
    let record = paths::sandbox_record(&home, "s3");
    home::write_record(
        &record,
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", t("s3")),
            ("project", t("shop/app")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("s3")),
        ]),
    )
    .unwrap();
    let before = std::fs::read(&record).unwrap();
    let held = refused(&home, "workspace.mount", &mount("s3", "shop/app", false));
    assert_eq!(held.code, "Unsupported", "{held:?}");
    assert!(held.message.contains("earlier build"), "{held:?}");
    assert_eq!(
        held.detail.get_text("fix"),
        Some("layerfs sandbox remove s3")
    );
    unchanged(&home, "s3", &record, &before);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn workspaces_per_daemon_is_one_to_256_and_a_machine_records_it() {
    let home = home_with_stores("k");
    for k in [0, 257] {
        let args = [("name", t("k1")), ("workspaces", SdkValue::Int(k))];
        let held = refused(&home, "sandbox.create", &args);
        assert_eq!(held.code, "InvalidInput", "{k}: {held:?}");
        assert!(!paths::sandbox_dir(&home, "k1").exists(), "{k}");
        let args = [("machine", t("box")), ("workspaces", SdkValue::Int(k))];
        let held = refused(&home, "machine.update", &args);
        assert_eq!(held.code, "InvalidInput", "{k}: {held:?}");
    }
    let args = [("machine", t("box")), ("workspaces", SdkValue::Int(8))];
    call(&home, "machine.update", &args).unwrap();
    let machine = home::read_record(&paths::machine_record(&home, "box"))
        .unwrap()
        .unwrap();
    assert_eq!(machine.get_int("workspaces"), Some(8), "{machine:?}");
    std::fs::remove_dir_all(&home).unwrap();
}
