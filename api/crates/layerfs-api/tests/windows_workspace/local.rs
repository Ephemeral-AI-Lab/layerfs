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
    for name in ["project.init", "store.create", "branch.fork", "commit.get"] {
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

pub(super) fn cli(root: &Path, args: &[&str], expected: Option<&str>) -> SdkValue {
    let exe = PathBuf::from(std::env::var_os("LAYERFS_TEST_CLI").unwrap());
    cli_with(&exe, root, args, expected)
}

fn cli_with(exe: &Path, root: &Path, args: &[&str], expected: Option<&str>) -> SdkValue {
    execute(exe, root, args, expected, None)
}

pub(super) fn stdin_command(
    root: &Path,
    args: &[&str],
    input: &[u8],
    expected: Option<&str>,
) -> SdkValue {
    let exe = PathBuf::from(std::env::var_os("LAYERFS_TEST_CLI").unwrap());
    execute(&exe, root, args, expected, Some(input))
}

fn execute(
    exe: &Path,
    root: &Path,
    args: &[&str],
    expected: Option<&str>,
    input: Option<&[u8]>,
) -> SdkValue {
    assert!(exe.is_absolute() && exe.is_file());
    let mut process = Command::new(exe)
        .args(args)
        .args(["--detail", "--json"])
        .env("LAYERFS_ROOT", root)
        .env_remove("LAYERFS_TEST_NTFS_ROOT")
        .env_remove("LAYERFS_TEST_POSTGRES_URL")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(bytes) = input {
        use std::io::Write;
        process.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    let end = Instant::now() + Duration::from_secs(9);
    while process.try_wait().unwrap().is_none() {
        if Instant::now() >= end {
            let _ = process.kill();
            process.wait().unwrap();
            panic!("local call timed out");
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let status = process.try_wait().unwrap().expect("CLI already exited");
    // Process exit and EOF are different observations. A long-lived
    // service must not keep the calling process's output pipes open.
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = send.send(process.wait_with_output());
    });
    let result = receive
        .recv_timeout(Duration::from_secs(3))
        .unwrap_or_else(|_| {
            panic!(
                "{}.{} exited with {status} but its output was not closed",
                args[0], args[1]
            )
        })
        .unwrap();
    assert_eq!(result.status, status);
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
    let exe = PathBuf::from(std::env::var_os("LAYERFS_TEST_CLI").unwrap());
    provision_with(temp, &exe)
}

pub(super) fn provision_with(temp: &Path, exe: &Path) -> (PathBuf, String) {
    provision_source(temp, exe, |_| {})
}

pub(super) fn provision_source(
    temp: &Path,
    exe: &Path,
    fill: impl FnOnce(&Path),
) -> (PathBuf, String) {
    let cli =
        |root: &Path, args: &[&str], expected: Option<&str>| cli_with(exe, root, args, expected);
    let root = temp.join("controller");
    let source = temp.join("source");
    fs::create_dir(&source).unwrap();
    fill(&source);
    cli(&root, &["home", "init"], None);
    let store = cli(&root, &["store", "create", "store"], None);
    assert_eq!(store.get_text("profile"), Some("normal"));
    assert_eq!(store.get_text("engine"), Some("sqlite"));
    let project = cli(
        &root,
        &["project", "init", "store/windows", source.to_str().unwrap()],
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
    fs::hard_link(bad.join("ignored"), temp.join("outside")).unwrap();
    cli(
        &root,
        &["project", "init", "store/other", bad.to_str().unwrap()],
        Some("Unsupported"),
    );
    assert_eq!(fs::read(bad.join("ignored")).unwrap(), b"untouched");
    assert_eq!(fs::read(temp.join("outside")).unwrap(), b"untouched");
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

/// Each inconsistency has a complete independent CLI-created Store and
/// exactly one altered field. Keep every original and altered record in
/// the isolated test directory. Nothing may be repaired during admission.
#[test]
#[ignore = "fresh private NTFS, matching native CLI and SDK"]
fn inconsistent_local_records() {
    use layerfs_protocol::provision::manifest::StoreManifest;
    let temp = new_root();
    let project = ProjectRef::parse("store/windows").unwrap();
    let mut unexpected = Vec::new();
    for label in [
        "stack",
        "installed",
        "sqlite",
        "project_version",
        "store_version",
        "leftovers",
    ] {
        let dir = temp.join(label);
        fs::create_dir(&dir).unwrap();
        let (root, _) = provision(&dir);
        let home = disk::root::home(Some(&root)).unwrap();
        assert!(installed(&home, &project).is_ok());
        let path = if matches!(label, "sqlite" | "store_version" | "leftovers") {
            paths::store_record(&home, "store")
        } else {
            paths::project_record(&home, "store", "windows")
        };
        let record = disk::read_record(&path).unwrap().unwrap();
        let original = fs::read(&path).unwrap();
        let saved = dir.join("before.json");
        let mut before = fs::File::create_new(&saved).unwrap();
        std::io::Write::write_all(&mut before, &original).unwrap();
        drop(before);
        let (key, value) = match label {
            "stack" => {
                let mut stack = record.get_text("stack").unwrap().to_owned();
                let tail = stack.pop().unwrap();
                stack.push(if tail == '0' { '1' } else { '0' });
                ("stack", SdkValue::text(stack))
            }
            "installed" => {
                let Some(SdkValue::Bytes(bytes)) = record.get("installed") else {
                    panic!("installed record")
                };
                let mut manifest = StoreManifest::decode(bytes).unwrap();
                let mut version = manifest.host_sqlite.clone();
                version.push('1');
                manifest.daemon_sqlite = Some(version);
                ("installed", SdkValue::Bytes(manifest.encode().unwrap()))
            }
            "sqlite" => ("sqlite", SdkValue::text("")),
            "leftovers" => (
                "leftovers",
                SdkValue::List(vec![SdkValue::map([("kind", SdkValue::text("unknown"))])]),
            ),
            _ => ("v", SdkValue::Int(disk::RECORD_VERSION + 1)),
        };
        disk::write_record(&path, &disk::with_field(record, key, value)).unwrap();
        let changed = fs::read(&path).unwrap();
        assert!(changed != original);
        if let Err(error) = installed(&home, &project) {
            assert_eq!(error.code, "InvalidInput", "{label}");
            let runtime = dir.join("service");
            let failure = layerfs_api::WindowsNfsSession::start(&root, "store/windows", &runtime)
                .err()
                .expect("service must refuse the invalid record");
            assert_eq!(failure.code, "InvalidInput", "{label}");
            assert!(!runtime.exists() && !dir.join("service.guard").exists());
            cli(
                &root,
                &["branch", "fork", "store/windows", "refused"],
                Some("InvalidInput"),
            );
            println!("CHECK refused inconsistent {label} before launch");
        } else {
            unexpected.push(label);
        }
        assert!(fs::read(&path).unwrap() == changed);
        assert!(fs::read(saved).unwrap() == original);
    }
    assert!(
        unexpected.is_empty(),
        "accepted inconsistent fields {unexpected:?}"
    );
    println!("CHECK six isolated records retained, no repair or service startup");
}

#[test]
#[ignore = "fresh private NTFS controller, CLI and SQLite Normal"]
fn private_controller_is_outside_the_importable_tree() {
    let temp = new_root();
    let (root, _head) = provision(&temp);
    let home = disk::root::home(Some(&root)).unwrap();
    let protected = root.join("windows-nfs");
    fs::create_dir(&protected).unwrap();
    let inside = home.join("input");
    fs::create_dir(&inside).unwrap();

    // A source beside Home can contain protected session records.
    // An empty folder must be rejected there, even before any are written.
    let alternate = temp.join("CONTROLLER").join("WINDOWS-NFS");
    for p in [&protected, &alternate, &inside, &root, &temp] {
        cli(
            &root,
            &["project", "init", "store/newname", p.to_str().unwrap()],
            Some("Unsupported"),
        );
        assert!(!paths::project_dir(&home, "store", "newname")
            .try_exists()
            .unwrap());
    }
    assert!(fs::read_dir(&protected).unwrap().next().is_none());
    assert!(fs::read_dir(&inside).unwrap().next().is_none());

    // A common spelling prefix is not an ancestor. The refusals consumed
    // neither the project name nor the ability to start another acquisition.
    let sibling = temp.join("controller-extra");
    fs::create_dir(&sibling).unwrap();
    let extra = cli(
        &root,
        &[
            "project",
            "init",
            "store/newname",
            sibling.to_str().unwrap(),
        ],
        None,
    );
    assert_eq!(extra.get_text("outcome"), Some("created"));
    assert!(!extra.get_bool("unchanged"));
    let project = ProjectRef::parse("store/newname").unwrap();
    installed(&home, &project).unwrap();
    println!("CHECK refused controller descendants, case alias and ancestors, accepted a separate sibling");
}
