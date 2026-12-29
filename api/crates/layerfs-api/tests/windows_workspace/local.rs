//! A clean public CLI and call table. Provisioning here uses no fixture
//! keys, direct database writes or preseeded history.
use super::{call, find, guide, json, SdkValue};
use layerfs_home::{
    disk::{self, paths},
    names::ProjectRef,
};
use layerfs_store::backend::sqlite::installed;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn local_commands_and_help_are_limited_to_supported_operations() {
    for name in ["project.init", "store.create", "branch.fork"] {
        let call = find(name).unwrap();
        assert!(guide::example(name).is_some());
        for option in call.args.iter().chain(call.options) {
            assert!(guide::arg(name, option.name).is_some());
            assert_ne!(option.name, "machine");
        }
    }
    for name in [
        "store.connect",
        "store.remove",
        "project.delete",
        "branch.remove",
    ] {
        assert!(find(name).is_none());
    }
}

pub(super) fn new_root() -> PathBuf {
    let base = PathBuf::from(std::env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap());
    assert!(base.is_absolute());
    let temp = base.join("native");
    fs::create_dir(&temp).unwrap();
    temp
}

fn cli(root: &Path, args: &[&str], expected: Option<&str>) -> SdkValue {
    let exe = PathBuf::from(std::env::var_os("LAYERFS_TEST_CLI").unwrap());
    assert!(exe.is_absolute() && exe.is_file());
    let mut process = Command::new(exe)
        .args(args)
        .args(["--detail", "--json"])
        .env("LAYERFS_ROOT", root)
        .env_remove("LAYERFS_TEST_NTFS_ROOT")
        .env_remove("LAYERFS_TEST_POSTGRES_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(9);
    while process.try_wait().unwrap().is_none() {
        if Instant::now() >= end {
            let _ = process.kill();
            process.wait().unwrap();
            panic!("local call timed out");
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let result = process.wait_with_output().unwrap();
    let raw = if result.status.success() {
        &result.stdout
    } else {
        &result.stderr
    };
    let text = std::str::from_utf8(raw).unwrap().trim();
    assert!(!text.contains("cursor") && !text.contains("binding"));
    let value = json::parse(text).expect("public CLI JSON");
    println!(
        "CHECK native {}.{} result {:?}",
        args[0],
        args[1],
        value
            .get_text("error")
            .or_else(|| value.get_text("outcome"))
    );
    assert_eq!(value.get_text("error"), expected);
    assert_eq!(result.status.success(), expected.is_none());
    value
}

pub(super) fn provision(temp: &Path) -> (PathBuf, String) {
    let root = temp.join("controller");
    let empty = temp.join("source");
    fs::create_dir(&empty).unwrap();
    cli(&root, &["home", "init"], None);
    let store = cli(&root, &["store", "create", "store"], None);
    assert_eq!(store.get_text("profile"), Some("normal"));
    assert_eq!(store.get_text("engine"), Some("sqlite"));
    let project = cli(
        &root,
        &["project", "init", "store/windows", empty.to_str().unwrap()],
        None,
    );
    assert_eq!(project.get_text("outcome"), Some("created"));
    assert!(!project.get_bool("unchanged"));
    let branch = cli(&root, &["branch", "fork", "store/windows", "work"], None);
    assert_eq!(branch.get_text("outcome"), Some("forked"));
    let head = project.get_text("commit").unwrap();
    assert_eq!(branch.get_text("commit"), Some(head));
    assert_eq!(
        branch.get_text("root").unwrap(),
        project.get_text("root").unwrap()
    );
    assert_eq!(head.len(), 66);
    println!("CHECK public CLI created Normal Store project main and task Branch");
    (root, head.to_owned())
}

#[test]
#[ignore = "fresh private local NTFS and native CLI"]
fn store_project_and_branch() {
    let temp = new_root();
    let (root, head) = provision(&temp);
    let home = layerfs_home::disk::root::home(Some(&root)).unwrap();
    let source = temp.join("source");
    let project = ProjectRef::parse("store/windows").unwrap();
    let _verified = installed(&home, &project).unwrap();
    assert!(!paths::store_dir(&home, "store")
        .join("unused-fork-overlay.sqlite")
        .exists());
    cli(&root, &["store", "create", "store"], Some("Exists"));
    cli(
        &root,
        &["branch", "fork", "store/windows", "work"],
        Some("Exists"),
    );
    let bad = temp.join("nonempty");
    fs::create_dir(&bad).unwrap();
    fs::write(bad.join("ignored"), b"untouched").unwrap();
    cli(
        &root,
        &["project", "init", "store/other", bad.to_str().unwrap()],
        Some("Unsupported"),
    );
    assert_eq!(fs::read(bad.join("ignored")).unwrap(), b"untouched");
    assert!(!paths::project_dir(&home, "store", "other").exists());
    cli(
        &root,
        &["project", "init", "store/windows", bad.to_str().unwrap()],
        Some("Exists"),
    );
    let caller = || {
        (
            "caller",
            SdkValue::text(std::env::var("LAYERFS_CALLER").unwrap()),
        )
    };
    let answer = call(
        Some(&root),
        "project.init",
        SdkValue::map([
            caller(),
            ("project", SdkValue::text("store/windows")),
            ("folder", SdkValue::text(source.to_str().unwrap())),
        ]),
        &mut |_| {},
    )
    .unwrap();
    assert!(answer.get_bool("unchanged"));
    assert_eq!(answer.get_text("commit"), Some(head.as_str()));
    let forked = call(
        Some(&root),
        "branch.fork",
        SdkValue::map([
            caller(),
            ("project", SdkValue::text("store/windows")),
            ("name", SdkValue::text("peer")),
            ("from", SdkValue::text("work")),
        ]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(forked.get_text("commit"), Some(head.as_str()));
    println!("CHECK SDK verified same source and forked from work");
    // Wrong project and wrong Store authority each have independent files.
    let original = disk::read_record(&paths::project_record(&home, "store", "windows"))
        .unwrap()
        .unwrap();
    let wrong = ProjectRef::parse("store/mismatch").unwrap();
    let altered = disk::with_field(original.clone(), "name", SdkValue::text("mismatch"));
    disk::write_entity(&paths::project_record(&home, "store", "mismatch"), &altered).unwrap();
    assert!(installed(&home, &wrong).is_err());
    let other = call(
        Some(&root),
        "store.create",
        SdkValue::map([
            caller(),
            ("name", SdkValue::text("second")),
            ("detail", SdkValue::Bool(true)),
        ]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(other.get_text("profile"), Some("normal"));
    let swapped = disk::with_field(original, "store", SdkValue::text("second"));
    disk::write_entity(&paths::project_record(&home, "second", "windows"), &swapped).unwrap();
    assert!(installed(&home, &ProjectRef::parse("second/windows").unwrap()).is_err());
    assert!(installed(&home, &project).is_ok());
    println!("CHECK swapped Store and project records refused, original still available");
}
