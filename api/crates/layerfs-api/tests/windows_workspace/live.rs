//! Opt-in real driver proof. Each selected case owns one new
//! Store, one temporary home and a fresh daemon per phase.
use super::{
    client,
    controller::{address, start, Daemon, ANON},
    directory, fixture,
};
use layerfs_home::disk::with_field;
use layerfs_protocol::DaemonStore;
#[path = "../../../../../engine/crates/layerfs-daemon/tests/windows_nfs/test_store.rs"]
mod test_store;
use layerfs_protocol::sdk::SdkValue;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::path::PathBuf;

#[path = "local_live.rs"]
mod local_live;
#[path = "online.rs"]
mod online;
#[path = "session_loss.rs"]
mod session_loss;
pub(super) use local_live::registrations;
pub(super) use session_loss::interrupt_test_service;
#[path = "upgrade.rs"]
mod upgrade;

fn seed(label: &str) -> DaemonStore {
    test_store::seed(label, "work").0
}

struct Offered {
    receipt: SdkValue,
    ws: String,
    share: String,
    host: Ipv4Addr,
    port: u16,
    root: PathBuf,
    head: String,
}

impl Offered {
    fn open(daemon: &Daemon, id: u8, writable: bool) -> Self {
        Self::with_controller(daemon, id, writable, daemon.fresh(id))
    }

    fn with_controller<P>(daemon: &Daemon<P>, id: u8, writable: bool, fresh: SdkValue) -> Self {
        let mut args = vec!["mount", "store/windows", "work", "--host"];
        if writable {
            args.push("--writable");
        }
        let offer = daemon.run(&fresh, &args, None);
        assert_eq!(offer.get_text("outcome"), Some("offered"));
        assert_eq!(offer.get("read_only"), Some(&SdkValue::Bool(!writable)));
        assert_eq!(offer.get_text("id"), fresh.get_text("workspace"));
        let ws = offer.get_text("workspace").unwrap().to_owned();
        assert_eq!(ws, format!("host:{}", fresh.get_text("workspace").unwrap()));
        let namespace = offer.get_int("namespace").unwrap();
        let receipt = with_field(fresh, "namespace", SdkValue::Int(namespace));
        let receipt = with_field(receipt, "mount", offer.get("mount").unwrap().clone());
        let root = PathBuf::from(offer.get_text("path").unwrap());
        let host = address(id);
        let share = offer
            .get_text("path")
            .unwrap()
            .strip_prefix(&format!(r"\\{host}\"))
            .unwrap()
            .to_owned();
        let valid = |name: &str| {
            name.len() == 32
                && name
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        };
        if writable {
            let (public, private) = share.split_once('\\').unwrap();
            assert!(public == "layerfs" && valid(private));
        } else {
            assert!(valid(&share));
        }
        let share = share.replace('\\', "/");
        let port = u16::try_from(offer.get_int("port").unwrap()).unwrap();
        println!("CHECK CLI offered namespace {namespace}");
        for program in [client::MOUNT, client::NFS] {
            for tcp in [false, true] {
                assert_eq!(fixture::getport(host, program, tcp), port);
            }
        }
        println!("CHECK CLI portmapper UDP and TCP namespace {namespace}");
        let head = offer.get_text("commit").unwrap().to_owned();
        Self {
            receipt,
            ws,
            share,
            host,
            port,
            root,
            head,
        }
    }

    fn status<P>(&self, daemon: &Daemon<P>) -> u64 {
        let status = daemon.run(&self.receipt, &["status", &self.ws, "--observe-unc"], None);
        assert_eq!(status.get_text("activity"), Some("Attaching"));
        assert_eq!(status.get_text("commit"), Some(self.head.as_str()));
        let count = status
            .get_text("umnt_replies")
            .unwrap()
            .parse::<u64>()
            .unwrap();
        count
    }

    fn verify(&self, bytes: &[u8]) {
        assert!(fs::read(self.root.join("receipt.txt")).unwrap() == bytes);
        let mut observer = client::Client::connect((self.host, self.port).into(), ANON, ANON);
        let parent = observer.mnt(&format!("/{}", self.share));
        let file = observer.lookup(&parent, b"receipt.txt").unwrap().0;
        assert!(observer.read_all(&file, 8192) == bytes);
        println!("CHECK CLI Windows and NFS bytes {}", bytes.len());
    }

    fn observe_client<P>(&self, daemon: &Daemon<P>, witness: &str) {
        fixture::wait_for_late_umnt("CLI", &self.root.join(witness), || self.status(daemon));
    }

    fn drain<P>(&self, daemon: &Daemon<P>, witness: &str) {
        self.observe_client(daemon, witness);
        self.close_verified_export(daemon);
    }

    fn close_verified_export<P>(&self, daemon: &Daemon<P>) {
        let closed = daemon.run(
            &self.receipt,
            &["unmount", &self.ws, "--confirm-unc-closed"],
            None,
        );
        assert_eq!(closed.get_text("outcome"), Some("export_closed"));
        assert_eq!(closed.get("unmounted"), Some(&SdkValue::Bool(false)));
        let _tcp = TcpListener::bind((self.host, 111)).unwrap();
        let _udp = UdpSocket::bind((self.host, 111)).unwrap();
    }

    fn end<P>(&self, daemon: &Daemon<P>) {
        let ended = daemon.run(&self.receipt, &["unmount", &self.ws], None);
        assert!(ended.get_bool("unmounted"));
        assert_eq!(ended.get_text("cleanup"), Some("CLEANED"));
        let namespace = self.receipt.get_int("namespace").unwrap();
        let held = daemon.state.join(format!("{namespace}.sqlite"));
        assert!(!held.try_exists().unwrap());
        daemon.check_trace(&self.share);
        if let Some((_, private)) = self.share.split_once('/') {
            daemon.check_trace(private);
        }
        println!("CHECK CLI CLEANED overlay {namespace}");
    }
}

#[test]
#[ignore = "needs an ordinary Windows Client for NFS session, TCP/UDP 111, a provisioned CLI and daemon, and a private test Store"]
fn cli_unc_commit_restart() {
    commit_restart(|_| {});
}

#[test]
#[ignore = "needs the Windows UNC fixture and registered-view.exe from the Shell test build in a private session 0"]
fn cli_unc_shell_binding() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let probe = PathBuf::from(std::env::var_os("LAYERFS_TEST_UNC_VIEW").unwrap());
    assert!(probe.is_absolute() && probe.is_file());
    commit_restart(|offer| {
        let mut child = Command::new(&probe)
            .arg("--unc-binding")
            .env_remove("LAYERFS_TEST_POSTGRES_URL")
            .env_remove("LAYERFS_ROOT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let sent = writeln!(child.stdin.take().unwrap(), "{}", offer.root.display());
        let limit = Instant::now() + Duration::from_secs(8);
        let status =
            layerfs_os::process::wait(limit, Duration::from_millis(10), || child.try_wait());
        if !matches!(status, Ok(Some(_))) {
            if child.kill().is_ok() {
                child.wait().unwrap();
            }
            panic!("UNC binding probe did not exit cleanly");
        }
        let result = child.wait_with_output().unwrap();
        assert!(sent.is_ok() && result.stdout.is_empty());
        assert_eq!(result.status.code(), Some(0));
        assert!(result.stderr == b"view=0 ");
        println!("CHECK CLI bound the exact UNC root to the filesystem folder");
    });
}

fn commit_restart(check: impl Fn(&Offered)) {
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let store = seed("win_unc_cli");
    let temp = directory();
    let mut first = start(&temp, "writer", &store);
    let old = first.process.0.id();
    first.run(
        &first.fresh(141),
        &["mount", "store/windows", "main", "--host"],
        Some("InvalidInput"),
    );
    first.run(
        &first.fresh(140),
        &["mount", "store/windows", "absent-branch", "--host"],
        Some("NotFound"),
    );
    let a = Offered::open(&first, 142, true);
    a.status(&first);
    let bytes: Vec<u8> = (0..70169).map(|n| ((n * 47 + 11) % 251) as u8).collect();
    let mut file = fs::File::create_new(a.root.join("receipt.txt")).unwrap();
    file.write_all(&bytes).unwrap();
    file.sync_all().unwrap();
    drop(file);
    a.verify(&bytes);
    check(&a);
    first.run(&a.receipt, &["commit", &a.ws], Some("Busy"));
    let wrong = with_field(
        a.receipt.clone(),
        "instance",
        SdkValue::text("09".repeat(32)),
    );
    first.run(&wrong, &["status", &a.ws], Some("Unavailable"));
    first.run(&a.receipt, &["unmount", &a.ws], Some("Dirty"));
    a.drain(&first, "receipt.txt");
    first.run(&a.receipt, &["status", &a.ws], None);
    let commit = first.run(
        &a.receipt,
        &["commit", &a.ws, "--message", "Windows NFS CLI"],
        None,
    );
    assert_eq!(commit.get_text("outcome"), Some("committed"));
    assert_eq!(commit.get_text("message"), Some("Windows NFS CLI"));
    let head = commit.get_text("commit").unwrap();
    assert_ne!(head, a.head);
    println!("CHECK CLI committed {head}");
    a.end(&first);
    first.process.terminate();
    let mut next = start(&temp, "reader", &store);
    assert_ne!(old, next.process.0.id());
    let b = Offered::open(&next, 143, false);
    assert_eq!(b.head, head);
    b.status(&next);
    b.verify(&bytes);
    check(&b);
    let mut observer = client::Client::connect((b.host, b.port).into(), ANON, ANON);
    let parent = observer.mnt(&format!("/{}", b.share));
    assert_eq!(observer.touch(&parent, b"denied", 0o644).err(), Some(30));
    drop(observer);
    b.drain(&next, "receipt.txt");
    b.end(&next);
    next.process.terminate();
    println!(
        "CHECK CLI verified exact Commit after restart, {}",
        bytes.len()
    );
}

#[test]
#[ignore = "needs ordinary Windows NFS, isolated test Store, loopback 111 and the CLI/daemon build"]
fn cli_unc_rename_restart() {
    rename_restart(false);
}

#[test]
#[ignore = "requires the CLI rename fixtures and an isolated logon with Y: exclusively reserved"]
fn cli_unc_alias_rename_restart() {
    rename_restart(true);
}

fn rename_restart(alias: bool) {
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let store = seed("win_cli_rename");
    let temp = directory();
    let mut first = start(&temp, "first", &store);
    let a = Offered::open(&first, 144, true);
    let dir = a.root.join("stage");
    println!("CHECK CLI Windows directory create requested");
    fs::create_dir(&dir).unwrap();
    println!("CHECK CLI Windows directory created");
    let bytes: Vec<u8> = (0..70165).map(|n| ((n * 17 + 22) % 251) as u8).collect();
    for (name, data) in [
        ("note", bytes.as_slice()),
        ("kept", b"unchanged".as_slice()),
    ] {
        let mut f = fs::File::create_new(dir.join(name)).unwrap();
        f.write_all(data).unwrap();
        f.sync_all().unwrap();
    }
    let mut wire = client::Client::connect((a.host, a.port).into(), ANON, ANON);
    let parent = wire.mnt(&format!("/{}", a.share));
    let stage = wire.lookup(&parent, b"stage").unwrap().0;
    let file = wire.lookup(&stage, b"note").unwrap().0;
    let kept = wire.lookup(&stage, b"kept").unwrap().0;
    let names = |dir: &std::path::Path| {
        let mut names = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let temporary = dir.join("temporary");
    fs::create_dir(&temporary).unwrap();
    let scratch = temporary.join("scratch");
    {
        let mut file = fs::File::create_new(&scratch).unwrap();
        file.write_all(b"temporary contents").unwrap();
        file.sync_all().unwrap();
    }
    assert_eq!(names(&dir), ["kept", "note", "temporary"]);
    assert_eq!(names(&temporary), ["scratch"]);
    let tmp = wire.lookup(&stage, b"temporary").unwrap().0;
    let scratch_file = wire.lookup(&tmp, b"scratch").unwrap().0;
    assert!(wire.read_all(&scratch_file, 8192) == b"temporary contents");
    fs::remove_file(scratch).unwrap();
    assert_eq!(wire.lookup(&tmp, b"scratch").err(), Some(2));
    fs::remove_dir(temporary).unwrap();
    assert_eq!(wire.lookup(&stage, b"temporary").err(), Some(2));
    println!("CHECK CLI Windows directory enumerate and remove");
    // These refusals all leave the old name and both inodes untouched.
    let bad = with_field(
        a.receipt.clone(),
        "mount",
        SdkValue::text(u64::MAX.to_string()),
    );
    first.run(
        &bad,
        &["rename", &a.ws, "stage/note", "stale"],
        Some("InvalidInput"),
    );
    for (destination, error) in [
        ("../out", "InvalidInput"),
        ("NOTE", "InvalidInput"),
        ("LPT1.txt", "InvalidInput"),
        ("归档", "Unsupported"),
        ("kept", "Exists"),
    ] {
        first.run(
            &a.receipt,
            &["rename", &a.ws, "stage/note", destination],
            Some(error),
        );
    }
    assert_eq!(
        wire.rename(&stage, b"kept", &stage, b"note").err(),
        Some(17)
    );
    assert!(wire.lookup(&stage, b"kept").unwrap().0 == kept);
    assert!(wire.read_all(&kept, 8192) == b"unchanged");
    assert!(wire.lookup(&stage, b"note").unwrap().0 == file);
    assert!(wire.read_all(&file, 8192) == bytes);
    println!("CHECK CLI and NFS collisions preserved both entries");
    let native = a.root.join("ordinary");
    fs::create_dir(&native).unwrap();
    let folder = native.join("draft");
    fs::create_dir(&folder).unwrap();
    {
        let mut file = fs::File::create_new(folder.join("budget.txt")).unwrap();
        file.write_all(b"secure contents").unwrap();
        file.sync_all().unwrap();
    }
    let top = wire.lookup(&parent, b"ordinary").unwrap().0;
    let old_folder = wire.lookup(&top, b"draft").unwrap().0;
    let old_file = wire.lookup(&old_folder, b"budget.txt").unwrap().0;
    let from = r"ordinary\draft\budget.txt";
    for invalid in [
        r"stage\foreign",
        r"ordinary\elsewhere",
        r"ordinary\draft\..\traversal",
        r"ordinary\\draft\gap",
        r"ORDINARY\draft\changed",
        r"ordinary\draft\new:stream",
        r"\ordinary\draft\rooted",
        r"D:\destination",
        r"\\localhost\unrelated\other",
    ] {
        first.run(
            &a.receipt,
            &["rename", &a.ws, from, invalid],
            Some("InvalidInput"),
        );
    }
    assert!(wire.lookup(&old_folder, b"budget.txt").unwrap().0 == old_file);
    if alias {
        // The same share is insufficient when the mapping names a child.
        let nested = super::windows_alias::Alias::attach(&native);
        first.run(
            &a.receipt,
            &["rename", &a.ws, r"Y:\draft\budget.txt", "unrelated.txt"],
            Some("InvalidInput"),
        );
        assert!(wire.lookup(&old_folder, b"budget.txt").unwrap().0 == old_file);
        assert_eq!(wire.lookup(&old_folder, b"unrelated.txt").err(), Some(2));
        drop(nested);
        println!("CHECK CLI refused an alias below the export root");
    }
    let letter = alias.then(|| super::windows_alias::Alias::attach(&a.root));
    let (file_from, file_to, dir_from, dir_to) = if alias {
        let path = r"Y:\ordinary\draft\budget.txt";
        for wrong in [
            r"Y:\ordinary\elsewhere",
            r"Z:\ordinary\draft\wrong",
            r"Y:\ordinary\draft\..\wrong",
            r"Y:wrong",
            r"ordinary\draft\other",
        ] {
            first.run(
                &a.receipt,
                &["rename", &a.ws, path, wrong],
                Some("InvalidInput"),
            );
        }
        assert!(wire.lookup(&old_folder, b"budget.txt").unwrap().0 == old_file);
        (
            path,
            r"Y:\ordinary\draft\forecast report.txt",
            r"Y:\ordinary\draft",
            "final",
        )
    } else {
        (
            from,
            r"ordinary\draft\forecast report.txt",
            r"ordinary\draft",
            "ordinary/final",
        )
    };
    let renamed = first.run(&a.receipt, &["rename", &a.ws, file_from, file_to], None);
    assert_eq!(renamed.get_text("outcome"), Some("renamed"));
    assert_eq!(wire.lookup(&old_folder, b"budget.txt").err(), Some(2));
    assert!(wire.lookup(&old_folder, b"forecast report.txt").unwrap().0 == old_file);
    let folder_move = first.run(&a.receipt, &["rename", &a.ws, dir_from, dir_to], None);
    assert_eq!(folder_move.get_text("outcome"), Some("renamed"));
    assert_eq!(wire.lookup(&top, b"draft").err(), Some(2));
    assert!(wire.lookup(&top, b"final").unwrap().0 == old_folder);
    assert!(wire.read_all(&old_file, 8192) == b"secure contents");
    assert!(fs::read(native.join(r"final\forecast report.txt")).unwrap() == b"secure contents");
    if alias {
        drop(letter);
        println!("CHECK CLI verified DOS paths preserved file and directory handles");
    } else {
        println!("CHECK CLI two relative Windows paths preserved file and directory handles");
    }
    for (old, new) in [("stage/note", "receipt 7.txt"), ("stage", "renamed")] {
        let answer = first.run(&a.receipt, &["rename", &a.ws, old, new], None);
        assert_eq!(answer.get_text("outcome"), Some("renamed"));
    }
    assert_eq!(wire.lookup(&parent, b"stage").err(), Some(2));
    assert_eq!(wire.lookup(&stage, b"note").err(), Some(2));
    assert!(wire.lookup(&parent, b"renamed").unwrap().0 == stage);
    assert!(wire.lookup(&stage, b"receipt 7.txt").unwrap().0 == file);
    assert!(wire.read_all(&file, 8192) == bytes);
    assert!(fs::read(a.root.join("renamed/receipt 7.txt")).unwrap() == bytes);
    drop(wire);
    println!("CHECK CLI Windows file and directory kept their handles");
    a.drain(&first, "renamed/receipt 7.txt");
    first.run(
        &a.receipt,
        &["rename", &a.ws, "renamed", "after-close"],
        Some("InvalidInput"),
    );
    let commit = first.run(&a.receipt, &["commit", &a.ws], None);
    let saved = commit.get_text("commit").unwrap();
    assert_ne!(a.head, saved);
    println!("CHECK CLI committed {saved}");
    a.end(&first);
    first.process.terminate();
    let mut second = start(&temp, "restart", &store);
    let b = Offered::open(&second, 145, false);
    assert_eq!(b.head, saved);
    second.run(
        &b.receipt,
        &["rename", &b.ws, "renamed", "illegal"],
        Some("InvalidInput"),
    );
    println!("CHECK CLI Windows read after remount requested");
    assert!(fs::read(b.root.join("renamed/receipt 7.txt")).unwrap() == bytes);
    println!("CHECK CLI Windows read after remount finished");
    assert!(fs::read(b.root.join("renamed/kept")).unwrap() == b"unchanged");
    let mut wire = client::Client::connect((b.host, b.port).into(), ANON, ANON);
    let parent = wire.mnt(&format!("/{}", b.share));
    let renamed = wire.lookup(&parent, b"renamed").unwrap().0;
    assert_eq!(wire.lookup(&parent, b"stage").err(), Some(2));
    assert_eq!(wire.lookup(&renamed, b"note").err(), Some(2));
    assert_eq!(wire.lookup(&parent, b"illegal").err(), Some(2));
    assert_eq!(wire.lookup(&renamed, b"temporary").err(), Some(2));
    assert_eq!(names(&b.root.join("renamed")), ["kept", "receipt 7.txt"]);
    assert_eq!(names(&b.root.join("ordinary")), ["final"]);
    assert_eq!(
        names(&b.root.join(r"ordinary\final")),
        ["forecast report.txt"]
    );
    assert!(
        fs::read(b.root.join(r"ordinary\final\forecast report.txt")).unwrap() == b"secure contents"
    );
    let ordinary = wire.lookup(&parent, b"ordinary").unwrap().0;
    let finalized = wire.lookup(&ordinary, b"final").unwrap().0;
    let final_file = wire.lookup(&finalized, b"forecast report.txt").unwrap().0;
    assert_eq!(wire.lookup(&ordinary, b"draft").err(), Some(2));
    assert_eq!(wire.lookup(&finalized, b"budget.txt").err(), Some(2));
    assert!(wire.read_all(&final_file, 8192) == b"secure contents");
    println!("CHECK CLI relative Windows paths after Commit and restart");
    let receipt = wire.lookup(&renamed, b"receipt 7.txt").unwrap().0;
    assert!(wire.read_all(&receipt, 8192) == bytes);
    drop(wire);
    b.drain(&second, "renamed/receipt 7.txt");
    b.end(&second);
    second.process.terminate();
    let trace = fs::read_to_string(first.home.join("home/trace/calls.jsonl")).unwrap();
    assert!(
        trace.contains("rename")
            && !trace.contains("stage/note")
            && !trace.contains("receipt 7.txt")
            && !trace.contains("budget.txt")
            && !trace.contains("forecast report.txt")
    );
    println!(
        "CHECK CLI native sibling names after restart, {}",
        bytes.len()
    );
}

fn session(label: &str) -> (DaemonStore, PathBuf, Daemon) {
    session_with(label, start)
}

fn session_with(
    label: &str,
    serve: impl FnOnce(&std::path::Path, &str, &DaemonStore) -> Daemon,
) -> (DaemonStore, PathBuf, Daemon) {
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let store = seed(&format!("win_cli_{label}"));
    let temp = directory();
    let first = serve(&temp, "first", &store);
    let caller = std::env::var("LAYERFS_CALLER").unwrap();
    layerfs_api::call(
        Some(&first.home),
        "home.init",
        SdkValue::map([("caller", SdkValue::text(caller))]),
        &mut |_| {},
    )
    .unwrap();
    (store, temp, first)
}

impl Offered {
    fn write(&self, name: &str, bytes: &[u8]) {
        println!("CHECK CLI begin Windows create {name}");
        let mut file = fs::File::create_new(self.root.join(name)).unwrap();
        println!("CHECK CLI opened {name}");
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
        drop(file);
        println!("CHECK CLI Windows closed {name}");
    }
    fn check(&self, name: &str, need: Option<&[u8]>) {
        let mut wire = client::Client::connect((self.host, self.port).into(), ANON, ANON);
        let root = wire.mnt(&format!("/{}", self.share));
        let file = wire.lookup(&root, name.as_bytes());
        match need {
            Some(bytes) => {
                assert!(fs::read(self.root.join(name)).unwrap() == bytes);
                assert!(wire.read_all(&file.unwrap().0, 8192) == bytes);
            }
            None => {
                assert_eq!(file.err(), Some(2));
                assert!(
                    matches!(fs::metadata(self.root.join(name)), Err(e) if e.kind()==std::io::ErrorKind::NotFound)
                );
            }
        }
    }
    fn publish<P>(&self, daemon: &Daemon<P>) -> String {
        let answer = daemon.run(&self.receipt, &["commit", &self.ws], None);
        assert_eq!(answer.get_text("outcome"), Some("committed"));
        let head = answer.get_text("commit").unwrap();
        assert_ne!(head, self.head);
        println!("CHECK CLI committed {head}");
        head.to_owned()
    }
    fn backing<P>(&self, daemon: &Daemon<P>) -> PathBuf {
        daemon.state.join(format!(
            "{}.sqlite",
            self.receipt.get_int("namespace").unwrap()
        ))
    }
}

#[test]
#[ignore = "needs isolated test Store and three free Windows NFS loopback addresses"]
fn cli_unc_concurrent() {
    let (store, temp, mut first) = session("concurrent");
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(|| Offered::open(&first, 146, true));
        let right = scope.spawn(|| Offered::open(&first, 147, true));
        (left.join().unwrap(), right.join().unwrap())
    });
    assert_ne!(left.ws, right.ws);
    assert_ne!(
        left.receipt.get_int("namespace"),
        right.receipt.get_int("namespace")
    );
    assert_ne!(left.host, right.host);
    assert!(left.share != right.share);
    assert_eq!(left.head, right.head);
    std::thread::scope(|scope| {
        let a = scope.spawn(|| left.write("left", b"first writer"));
        let b = scope.spawn(|| right.write("right", b"second writer"));
        a.join().unwrap();
        b.join().unwrap();
    });
    left.check("left", Some(b"first writer"));
    left.check("right", None);
    right.check("left", None);
    right.check("right", Some(b"second writer"));
    println!("CHECK CLI simultaneous UNC mounts isolated");
    left.drain(&first, "left");
    let a = left.publish(&first);
    left.end(&first);
    right.status(&first);
    right.check("left", None);
    right.check("right", Some(b"second writer"));
    right.write("later", b"still writable");
    right.check("later", Some(b"still writable"));
    println!("CHECK CLI peer survived first close and Commit");
    right.drain(&first, "later");
    let b = right.publish(&first);
    assert_ne!(a, b);
    right.end(&first);
    first.process.terminate();
    let mut next = start(&temp, "restart", &store);
    let read = Offered::open(&next, 148, false);
    assert_eq!(read.head, b);
    read.check("left", Some(b"first writer"));
    read.check("right", Some(b"second writer"));
    read.check("later", Some(b"still writable"));
    read.drain(&next, "later");
    read.end(&next);
    next.process.terminate();
    println!("CHECK CLI both independent edits after restart");
}

#[test]
#[ignore = "terminates only the private test daemon after one publication and one dirty refusal"]
fn cli_unc_crash() {
    let (store, temp, mut first) = session("crash");
    let a = Offered::open(&first, 149, true);
    println!("CHECK CLI start first independent lookup");
    a.check("saved", None);
    println!("CHECK CLI first namespace confirmed missing over NFS and Windows");
    a.write("saved", b"published");
    a.check("saved", Some(b"published"));
    a.drain(&first, "saved");
    let head = a.publish(&first);
    let b = Offered::open(&first, 150, true);
    assert_eq!(b.head, head);
    b.check("pending", None);
    b.write("pending", b"not published");
    b.check("pending", Some(b"not published"));
    first.run(&b.receipt, &["unmount", &b.ws], Some("Dirty"));
    b.drain(&first, "pending");
    first.run(&b.receipt, &["status", &b.ws], None);
    // Leave a third export in Attaching, without the ClosedUnc handshake.
    // Only the handles for our own writes have been flushed and closed.
    let live = Offered::open(&first, 152, true);
    assert_eq!(live.head, head);
    live.write("live", b"export was open");
    live.check("live", Some(b"export was open"));
    // Keep this export active and dirty. Separate the three-overlay
    // custody check from killing a redirector before its late UMNT below.
    live.observe_client(&first, "live");
    live.status(&first);
    let mut witness = client::Client::connect((live.host, live.port).into(), ANON, ANON);
    let parent = witness.mnt(&format!("/{}", live.share));
    let file = witness.lookup(&parent, b"live").unwrap().0;
    assert!(witness.read_all(&file, 8192) == b"export was open");
    println!("CHECK CLI kill with active export");
    let old = first.process.0.id();
    first.process.terminate();
    drop(witness);
    {
        let _tcp = TcpListener::bind((live.host, 111)).unwrap();
        let _udp = UdpSocket::bind((live.host, 111)).unwrap();
    }
    first.run(&b.receipt, &["status", &b.ws], Some("Unavailable"));
    first.run(&live.receipt, &["status", &live.ws], Some("Unavailable"));
    let retained = [a.backing(&first), b.backing(&first), live.backing(&first)];
    let originals = retained.each_ref().map(|path| fs::read(path).unwrap());
    for image in &originals {
        assert!(!image.is_empty());
        println!("CHECK CLI NOT_CLEANED lost overlay");
    }
    let mut next = start(&temp, "restart", &store);
    assert_ne!(old, next.process.0.id());
    let view = Offered::open(&next, 151, false);
    assert_eq!(view.head, head);
    view.check("saved", Some(b"published"));
    view.check("pending", None);
    view.check("live", None);
    println!("CHECK CLI committed bytes verified before recovery drain");
    view.drain(&next, "saved");
    view.end(&next);
    next.process.terminate();
    for (path, before) in retained.iter().zip(&originals) {
        assert!(&fs::read(path).unwrap() == before);
    }
    println!("CHECK CLI crash only committed bytes after restart, three lost overlays unchanged");
}

#[test]
#[ignore = "kills the private daemon with a dirty Windows client before the late UMNT"]
fn cli_unc_loss_before_idle_unmount() {
    let (store, temp, mut first) = session("lost_client");
    let saved = Offered::open(&first, 153, true);
    saved.write("saved", b"published");
    saved.check("saved", Some(b"published"));
    saved.drain(&first, "saved");
    let head = saved.publish(&first);
    saved.end(&first);

    let live = Offered::open(&first, 154, true);
    assert_eq!(live.head, head);
    live.write("live", b"uncommitted");
    live.check("live", Some(b"uncommitted"));
    live.status(&first);
    let old = first.process.0.id();
    assert!(matches!(
        layerfs_nfs::LostUnc::after_exit(&mut first.process.0, &live.root, live.port),
        Err(error) if error.kind() == std::io::ErrorKind::Other
    ));
    println!("CHECK CLI immediate loss with active Windows client");
    first.process.terminate();
    let since = std::time::Instant::now();
    let lost =
        layerfs_nfs::LostUnc::after_exit(&mut first.process.0, &live.root, live.port).unwrap();
    {
        let _tcp = TcpListener::bind((live.host, 111)).unwrap();
        let _udp = UdpSocket::bind((live.host, 111)).unwrap();
    }
    first.run(&live.receipt, &["status", &live.ws], Some("Unavailable"));
    let path = live.backing(&first);
    let original = fs::read(&path).unwrap();
    assert!(!original.is_empty());
    println!("CHECK CLI NOT_CLEANED lost overlay");

    let mut next = start(&temp, "restart", &store);
    assert_ne!(old, next.process.0.id());
    let view = Offered::open(&next, 155, false);
    assert_eq!(view.head, head);
    view.check("saved", Some(b"published"));
    view.check("live", None);
    assert!(fs::read(&path).unwrap() == original);
    println!("CHECK CLI committed bytes verified before recovery drain");
    view.drain(&next, "saved");
    lost.wait().unwrap();
    let elapsed = since.elapsed();
    println!(
        "CHECK CLI old UMNT + UMNTALL and new drain in {} ms",
        elapsed.as_millis()
    );
    assert!(elapsed < std::time::Duration::from_secs(23));
    let _old_data = TcpListener::bind((live.host, live.port)).unwrap();
    view.end(&next);
    next.process.terminate();
    assert!(fs::read(&path).unwrap() == original);
    println!("CHECK CLI immediate loss kept only committed bytes");
}
