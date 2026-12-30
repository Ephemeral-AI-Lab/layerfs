//! Each operation invokes the deployed binary afresh. No controller,
//! daemon instance, key, or fixed discovery address is supplied by this test.
use super::{
    fixture,
    local::{cli, new_root, provision, stdin_command},
};
use layerfs_protocol::sdk::SdkValue;
use std::{
    fs,
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[path = "direct_loss.rs"]
mod loss;

const PROJECT: &str = "store/windows";

struct View<'a> {
    root: &'a Path,
    id: String,
    share: PathBuf,
    records: PathBuf,
    head: String,
    namespace: i64,
}

impl<'a> View<'a> {
    fn mount(root: &'a Path, write: bool) -> Self {
        let mut args = vec!["workspace", "mount", PROJECT, "work", "--host"];
        if write {
            args.push("--writable");
        }
        let value = cli(root, &args, None);
        let ws = value.get_text("workspace").unwrap();
        let id = ws.strip_prefix("host:").unwrap();
        assert_eq!(value.get_text("outcome"), Some("offered"));
        assert_eq!(value.get("read_only"), Some(&SdkValue::Bool(!write)));
        assert_eq!(value.get_text("id"), Some(id));
        for name in ["client", "server", "instance", "controller"] {
            assert!(value.get(name).is_none());
        }
        let share = PathBuf::from(value.get_text("path").unwrap());
        assert!(share.is_dir());
        let records = root.join("windows-nfs").join(id);
        for name in ["client.dpapi", "binding.dpapi"] {
            let record = fs::read(records.join(name)).unwrap();
            assert!(record.len() > 32);
            assert!(!record.windows(id.len()).any(|part| part == id.as_bytes()));
            assert!(!record.windows(8).any(|part| part == b"\"client\""));
        }
        assert!(!service_available());
        Self {
            root,
            id: ws.into(),
            share,
            records,
            head: value.get_text("commit").unwrap().to_owned(),
            namespace: value.get_int("namespace").unwrap(),
        }
    }

    fn run(&self, command: &str, args: &[&str], expected: Option<&str>) -> SdkValue {
        let mut all = vec!["workspace", command, &self.id];
        all.extend_from_slice(args);
        cli(self.root, &all, expected)
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.share.join(name);
        let mut file = fs::File::create_new(&path).unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(fs::read(path).unwrap() == bytes);
    }

    fn drain(&self, file: &str) {
        fixture::wait_for_late_umnt("standalone CLI", &self.share.join(file), || {
            self.run("status", &["--observe-unc"], None)
                .get_text("umnt_replies")
                .unwrap()
                .parse()
                .unwrap()
        });
        let closed = self.run("unmount", &["--confirm-unc-closed"], None);
        assert_eq!(closed.get_text("outcome"), Some("export_closed"));
        assert_eq!(closed.get("unmounted"), Some(&SdkValue::Bool(false)));
    }

    fn backing(&self) -> PathBuf {
        self.records
            .join("runtime")
            .join(format!("{}.sqlite", self.namespace))
    }

    fn unmount(&self) {
        let overlay = self.backing();
        assert!(overlay.is_file());
        let ended = self.run("unmount", &[], None);
        assert_eq!(ended.get_text("outcome"), Some("unmounted"));
        assert!(ended.get_bool("unmounted"));
        assert_eq!(ended.get_text("cleanup"), Some("CLEANED"));
        assert!(!overlay.try_exists().unwrap());
    }
}

// The only copy in this private test kit was writable before mount.
// Only check whether Windows still holds its executable image. Never
// truncate, replace, delete or write to it.
fn service_available() -> bool {
    let service = PathBuf::from(std::env::var_os("LAYERFS_TEST_DAEMON").unwrap());
    match fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(service)
    {
        Ok(_) => true,
        Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) => false,
        Err(e) => panic!("unexpected service image check {e}"),
    }
}

fn wait_for_idle() {
    let deadline = Instant::now() + Duration::from_secs(6);
    while !service_available() {
        assert!(
            Instant::now() < deadline,
            "service image still active after final detach"
        );
        std::thread::sleep(Duration::from_millis(40));
    }
    println!("CHECK standalone CLI released the service image");
}

fn refused_records(temp: &Path, view: &View<'_>) {
    let root = temp.join("foreign");
    cli(&root, &["home", "init"], None);
    let id = view.id.strip_prefix("host:").unwrap();
    let copy = root.join("windows-nfs").join(id);
    fs::create_dir_all(&copy).unwrap();
    for name in ["client.dpapi", "binding.dpapi"] {
        fs::copy(view.records.join(name), copy.join(name)).unwrap();
    }
    cli(
        &root,
        &["workspace", "status", &view.id],
        Some("Unavailable"),
    );
    let bad = "12".repeat(32);
    let path = view.root.join("windows-nfs").join(&bad);
    fs::create_dir(&path).unwrap();
    fs::write(path.join("client.dpapi"), b"damaged receipt").unwrap();
    let wrong = format!("host:{bad}");
    cli(
        view.root,
        &["workspace", "status", &wrong],
        Some("NotFound"),
    );
    fs::write(path.join("binding.dpapi"), b"damaged binding").unwrap();
    cli(
        view.root,
        &["workspace", "unmount", &wrong],
        Some("Unavailable"),
    );
    // An explicit caller credential never falls back to the private one.
    stdin_command(
        view.root,
        &["workspace", "status", &view.id, "--controller-stdin"],
        b"{}",
        Some("InvalidInput"),
    );
    let answer = view.run("status", &[], None);
    assert_eq!(answer.get_text("commit"), Some(view.head.as_str()));
    println!("CHECK copied and damaged receipts refused. Original Workspace still active");
}

#[test]
#[ignore = "fresh private NTFS root, installed CLI and service, Client for NFS"]
fn independent_cli_publish_and_restart() {
    assert!(service_available());
    let temp = new_root();
    let (root, base) = provision(&temp);
    cli(
        &root,
        &["workspace", "mount", "store/missing", "work", "--host"],
        Some("NotFound"),
    );
    cli(
        &root,
        &["workspace", "mount", PROJECT, "main", "--host"],
        Some("InvalidInput"),
    );
    assert!(!root.join("windows-nfs").try_exists().unwrap());
    assert!(service_available());
    let first = View::mount(&root, true);
    assert_eq!(first.head, base);
    refused_records(&temp, &first);
    let bytes: Vec<_> = (0..70169).map(|i| ((i * 71 + 13) % 251) as u8).collect();
    first.write("before.bin", &bytes);
    first.run("rename", &["before.bin", "proof.bin"], None);
    assert!(!first.share.join("before.bin").try_exists().unwrap());
    assert!(fs::read(first.share.join("proof.bin")).unwrap() == bytes);
    first.run("unmount", &[], Some("Dirty"));
    let key = "e7552d6688e44d7297c3d2cb04ea3ea5";
    let command = [
        "workspace",
        "commit",
        &first.id,
        "--flush-files-stdin",
        "--attempt",
        key,
        "--message",
        "live Windows files",
    ];
    stdin_command(&root, &command, b"[]", Some("InvalidInput"));
    let live = stdin_command(&root, &command, br#"["proof.bin"]"#, None);
    assert_eq!(live.get_text("attempt"), Some(key));
    assert_eq!(live.get_text("outcome"), Some("committed"));
    let id = live.get_text("commit").unwrap();
    let saved = cli(&root, &["commit", "get", PROJECT, "--attempt", key], None);
    assert_eq!(saved.get_text("commit"), Some(id));
    println!(
        "CHECK separate CLI processes mounted, wrote, renamed, published and queried without keys"
    );
    first.write("later.txt", b"after first publication");
    first.drain("later.txt");
    let second = first.run("commit", &["--message", "after client close"], None);
    let next = second.get_text("attempt").unwrap();
    let head = second.get_text("commit").unwrap();
    assert_ne!(head, id);
    first.unmount();
    wait_for_idle();
    let detail = cli(
        &root,
        &[
            "commit",
            "get",
            PROJECT,
            "--attempt",
            next,
            "--branch",
            "work",
        ],
        None,
    );
    assert_eq!(detail.get_text("parent"), Some(id));
    assert_eq!(detail.get_text("commit"), Some(head));
    let reader = View::mount(&root, false);
    assert_ne!(reader.id, first.id);
    assert_eq!(reader.head, head);
    assert!(fs::read(reader.share.join("proof.bin")).unwrap() == bytes);
    assert_eq!(
        fs::read(reader.share.join("later.txt")).unwrap(),
        b"after first publication"
    );
    reader.drain("proof.bin");
    reader.unmount();
    wait_for_idle();
    println!("CHECK standalone CLI restarted with two exact publications and 70169 original bytes");
}

// The caller keeps only the user-selected key. The OS discards the
// reply bytes, so no later assertion can use a captured Commit id.
fn publish_without_stdout(view: &View<'_>, attempt: &str) {
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::var_os("LAYERFS_TEST_CLI").unwrap())
        .args([
            "workspace",
            "commit",
            &view.id,
            "--attempt",
            attempt,
            "--flush-files-stdin",
            "--message",
            "no reply bytes",
            "--json",
        ])
        .env("LAYERFS_ROOT", view.root)
        .env_remove("LAYERFS_TEST_NTFS_ROOT")
        .env_remove("LAYERFS_TEST_POSTGRES_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"["saved.txt"]"#)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("no CLI exit for a request with discarded output");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "fresh private NTFS root, installed CLI and service, Client for NFS"]
fn parallel_mounts_and_discarded_commit_output() {
    assert!(service_available());
    let (root, base) = provision(&new_root());
    let left = View::mount(&root, true);
    left.write("saved.txt", b"published once");
    let key = "0f28fe9cf4d8488693ffd6a04500fc56";
    publish_without_stdout(&left, key);
    let found = cli(&root, &["commit", "get", PROJECT, "--attempt", key], None);
    let head = found.get_text("commit").unwrap();
    // The first Commit on this Branch refers to the fork through
    // base. Only a later Commit has a same-Branch parent.
    assert_eq!(found.get_text("branch"), Some("work"));
    assert_eq!(found.get_text("base"), Some(base.as_str()));
    assert!(matches!(found.get("parent"), None | Some(SdkValue::Null)));
    assert_eq!(found.get_text("message"), Some("no reply bytes"));
    assert_ne!(head, base);
    let right = View::mount(&root, false);
    assert_ne!(left.id, right.id);
    assert_ne!(left.share, right.share);
    assert_eq!(head, right.head);
    assert_eq!(left.run("status", &[], None).get_text("commit"), Some(head));
    left.write("scratch.bin", b"left only");
    left.run("unmount", &[], Some("Dirty"));
    assert!(!right.share.join("scratch.bin").try_exists().unwrap());
    assert_eq!(
        fs::read(right.share.join("saved.txt")).unwrap(),
        b"published once"
    );
    println!(
        "CHECK live independent mounts share only the published bytes, Commit found without stdout"
    );
    assert_ne!(left.backing(), right.backing());
    left.drain("scratch.bin");
    left.unmount();
    assert!(right.backing().is_file());
    assert_eq!(
        right.run("status", &[], None).get_text("commit"),
        Some(head)
    );
    assert_eq!(
        fs::read(right.share.join("saved.txt")).unwrap(),
        b"published once"
    );
    right.drain("saved.txt");
    right.unmount();
    wait_for_idle();
    let recovered = cli(
        &root,
        &[
            "commit",
            "get",
            PROJECT,
            "--attempt",
            key,
            "--branch",
            "work",
        ],
        None,
    );
    assert_eq!(recovered.get_text("commit"), Some(head));
    println!("CHECK peer survived terminal discard, same attempt after both services exited");
}

#[test]
#[ignore = "fresh private NTFS source, installed CLI and service, Client for NFS"]
fn a_blocked_reclamation_does_not_undo_close_or_get_replayed() {
    assert!(service_available());
    let temp = new_root();
    let (root, base) = provision(&temp);
    let view = View::mount(&root, true);
    assert_eq!(view.head, base);
    view.write("unpublished.txt", b"owned by this Workspace");
    view.drain("unpublished.txt");
    let file = view.backing();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&file)
        .unwrap();
    let ended = view.run("unmount", &[], None);
    assert_eq!(ended.get_text("outcome"), Some("unmounted"));
    assert!(ended.get_bool("unmounted"));
    assert_eq!(ended.get_text("cleanup"), Some("NOT_CLEANED"));
    wait_for_idle();
    let bytes = fs::read(&file).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    assert_eq!(held.metadata().unwrap().len(), bytes.len() as u64);
    drop(held);
    // A new service cannot assume it owns a previous process's file.
    let fresh = View::mount(&root, true);
    assert_eq!(fresh.head, base);
    assert!(!fresh.share.join("unpublished.txt").try_exists().unwrap());
    assert!(fs::read(&file).unwrap() == bytes);
    fresh.write("witness.txt", b"second Workspace");
    fresh.drain("witness.txt");
    fresh.unmount();
    wait_for_idle();
    assert!(fs::read(file).unwrap() == bytes);
    println!("CHECK confirmed Close retained a blocked overlay without replay");
}

#[test]
#[ignore = "fresh private NTFS source, installed CLI and service, Client for NFS"]
fn populated_import_then_edit_and_reopen() {
    assert!(service_available());
    let temp = new_root();
    let cli = std::env::var_os("LAYERFS_TEST_CLI").unwrap();
    let bytes: Vec<u8> = (0..70169).map(|i| ((i * 37 + 11) % 251) as u8).collect();
    let (root, base) = super::local::provision_source(&temp, Path::new(&cli), |source| {
        fs::create_dir(source.join("folder")).unwrap();
        fs::create_dir(source.join("folder/empty")).unwrap();
        fs::write(source.join("folder/raw.bin"), &bytes).unwrap();
        fs::write(source.join("note.txt"), b"imported").unwrap();
    });
    let first = View::mount(&root, true);
    assert_eq!(first.head, base);
    assert!(first.share.join("folder/empty").is_dir());
    assert!(fs::read(first.share.join("folder/raw.bin")).unwrap() == bytes);
    let path = first.share.join("note.txt");
    assert_eq!(fs::read(&path).unwrap(), b"imported");
    let mut f = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    f.write_all(b"new").unwrap();
    f.sync_all().unwrap();
    drop(f);
    assert_eq!(fs::read(&path).unwrap(), b"new");
    first.drain("note.txt");
    let saved = first.run("commit", &["--message", "change imported note"], None);
    let head = saved.get_text("commit").unwrap();
    assert_ne!(head, base);
    first.unmount();
    wait_for_idle();
    let fresh = View::mount(&root, false);
    assert_ne!(fresh.id, first.id);
    assert_eq!(fresh.head, head);
    assert_eq!(fs::read(fresh.share.join("note.txt")).unwrap(), b"new");
    assert!(fs::read(fresh.share.join("folder/raw.bin")).unwrap() == bytes);
    assert!(fresh.share.join("folder/empty").is_dir());
    fresh.drain("note.txt");
    fresh.unmount();
    wait_for_idle();
    assert_eq!(fs::read(temp.join("source/note.txt")).unwrap(), b"imported");
    assert!(fs::read(temp.join("source/folder/raw.bin")).unwrap() == bytes);
    println!("CHECK imported 70169 bytes, shortened one file, reopened Commit and retained source");
}

#[test]
#[ignore = "fresh private NTFS root, installed CLI and service, Client for NFS"]
fn second_name_blocks_disposal_after_verified_close() {
    assert!(service_available());
    let temp = new_root();
    let (root, _) = provision(&temp);
    let view = View::mount(&root, true);
    view.write("linked.txt", b"private");
    view.drain("linked.txt");
    let file = view.backing();
    let alias = temp.join("alias.bin");
    fs::hard_link(&file, &alias).unwrap();
    let ended = view.run("unmount", &[], None);
    assert_eq!(ended.get_text("outcome"), Some("unmounted"));
    assert!(ended.get_bool("unmounted"));
    assert_eq!(ended.get_text("cleanup"), Some("NOT_CLEANED"));
    wait_for_idle();
    let bytes = fs::read(&file).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    assert!(fs::read(alias).unwrap() == bytes);
    println!("CHECK both names of a linked Workspace survived terminal close");
}
