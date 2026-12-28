//! The typed Sandbox, daemon and Workspace records (layerfs-project#108)
//! keep their JSON as read: field order, null against absent, unknown and
//! mistyped fields; a changed field keeps its place and a new one comes
//! last, as the untyped records did.
use layerfs_home::json::{parse, print};
use layerfs_home::record::intent::Op;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{DaemonRecord, SandboxRecord, WorkspaceRecord};
use layerfs_sandbox::route::machine::Started;

fn value(text: &str) -> SdkValue {
    parse(text).unwrap()
}

/// A fresh, opened home of its own under the temp directory.
fn scratch_home(tag: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("lfs-codec-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    layerfs_home::disk::layout::open(&home).expect("a new home");
    home
}

#[test]
fn a_waiter_of_a_removed_sandbox_folder_takes_the_same_lock() {
    use std::sync::mpsc;
    let home = scratch_home("waiter");
    let directory = home.join("sandbox/s1");
    layerfs_home::disk::private_dir(&directory).unwrap();
    let first = layerfs_sandbox::record::discovery::guard(&directory).unwrap();
    let (taken, held) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let waiter = {
        let directory = directory.clone();
        std::thread::spawn(move || {
            let guard = layerfs_sandbox::record::discovery::guard(&directory).unwrap();
            taken.send(()).unwrap();
            released.recv().unwrap();
            drop(guard);
        })
    };
    std::fs::remove_dir_all(&directory).unwrap();
    drop(first);
    held.recv().unwrap();
    assert!(
        layerfs_sandbox::record::discovery::guard_soon(&directory, std::time::Duration::ZERO)
            .unwrap()
            .is_none()
    );
    release.send(()).unwrap();
    waiter.join().unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn removing_a_sandbox_folder_keeps_its_discovery_lock_inode() {
    use std::os::unix::fs::MetadataExt;
    let home = scratch_home("turn");
    let directory = home.join("sandbox/s1");
    layerfs_home::disk::private_dir(&directory).unwrap();
    let first = layerfs_sandbox::record::discovery::guard(&directory).unwrap();
    let lock = home.join("sandbox/.s1.lock");
    let inode = std::fs::metadata(&lock).unwrap().ino();
    assert!(!directory.join("serve.lock").exists());
    std::fs::remove_dir_all(&directory).unwrap();
    drop(first);
    let second = layerfs_sandbox::record::discovery::guard(&directory).unwrap();
    assert_eq!(std::fs::metadata(lock).unwrap().ino(), inode);
    drop(second);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn only_layout_five_sandbox_records_are_current() {
    let old = SandboxRecord::from_record("s1", value(r#"{"layout":4,"id":"s1"}"#));
    assert!(!old.current());
    assert!(old.outdated());
    let current = SandboxRecord::from_record("s1", value(r#"{"layout":5,"id":"s1"}"#));
    assert!(current.current());
    assert!(!current.outdated());
}

/// A second process has its own in-memory turn table, so only the OS lock
/// can exclude it after a close deletes and recreates the Sandbox folder.
#[test]
fn recreated_sandbox_excludes_another_process() {
    use layerfs_sandbox::record::discovery::{guard, guard_soon};
    use std::process::Command;
    use std::time::Duration;

    const CHILD: &str = "LAYERFS_TEST_RECREATED_SANDBOX";
    if let Some(dir) = std::env::var_os(CHILD) {
        let acquired = guard_soon(std::path::Path::new(&dir), Duration::ZERO).unwrap();
        println!("acquired={}", acquired.is_some());
        return;
    }

    let home = scratch_home("process");
    let dir = home.join("sandbox/s1");
    layerfs_home::disk::private_dir(&dir).unwrap();
    let held = guard(&dir).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    layerfs_home::disk::private_dir(&dir).unwrap();
    let probe = |expected: bool| {
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "codec::recreated_sandbox_excludes_another_process",
                "--nocapture",
            ])
            .env(CHILD, &dir)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let stdout = String::from_utf8(result.stdout).unwrap();
        assert!(stdout.contains(&format!("acquired={expected}")), "{stdout}");
    };
    probe(false);
    drop(held);
    probe(true);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_sandbox_record_reads_and_writes_back_the_same_json() {
    for text in [
        // a native record: `daemon` came mid-create, before `id`
        r#"{"v":1,"name":"t1","project":"shop/api","machine":"macos-host","created":3,"backend":"process","route":"nfs","runtime_id":"c0","daemon":{"platform":"mac","name":"lfs-0-t1","container":"c0","runtime":"process","uid":501,"gid":20,"directory":"/r/lfs-0-t1","pid":7,"start":"9","boot":"00000000000000000000000000000001","port":5,"image":"local","labels":[{"key":"layerfs.role","value":"sandbox"}]},"id":"t1","platform":"mac","runtime":"process","image":"local"}"#,
        // nulls, a mistyped field and an unknown one
        r#"{"name":"b","id":null,"created":"soon","left":"ended","extra":[1,{"a":null}],"daemon":{"name":null,"runtime":"namespaces","platform":"lima","image":null,"docker":"/var/run/docker.sock"}}"#,
        // labels of another shape and a daemon that is not a map
        r#"{"daemon":{"labels":[{"value":"v","key":"k","more":1}]},"image":7}"#,
        r#"{"daemon":"none","op":"not an intent"}"#,
        // a legacy record whose daemon names a forward: the route is gone,
        // but the unknown field round-trips untouched, never misread
        r#"{"v":1,"name":"old","machine":"macos-host","daemon":{"platform":"mac","runtime":"process","pid":7,"start":"9","forward":{"pid":11,"address":"tcp://127.0.0.1:9000","log":"forward.log"}}}"#,
    ] {
        let record = SandboxRecord::from_record("b", value(text));
        assert_eq!(print(&record.to_record()), text);
    }
}

#[test]
fn typed_fields_read_as_the_untyped_record_read_them() {
    let text = r#"{"name":"b","id":null,"image":7,"machine":"docker","daemon":{"labels":[{"value":"v","key":"k"}],"name":"lfs-x-b"}}"#;
    let record = SandboxRecord::from_record("b", value(text));
    assert_eq!(record.id(), None);
    assert_eq!(record.image(), None);
    assert_eq!(record.machine(), "docker");
    // a record of layout 3 keeps its one daemon as `daemon`
    let daemon = record.layout_3_daemon().unwrap();
    assert_eq!(daemon.name(), Some("lfs-x-b"));
    assert!(daemon.retired());
    // a Sandbox of the retired docker backend names the container its
    // record keeps, and none when it keeps none: no name is computed
    assert_eq!(record.retired_container(), None);
    let retired = |daemon: &str| {
        let text = format!(r#"{{"name":"b","backend":"docker","daemon":{daemon}}}"#);
        SandboxRecord::from_record("b", value(&text)).retired_container()
    };
    assert_eq!(
        retired(r#"{"name":"lfs-x-b"}"#),
        Some(Some("lfs-x-b".to_owned()))
    );
    assert_eq!(retired("{}"), Some(None));
    // labels of another shape than `[{ key, value }]` are refused
    let refusal = daemon.labels().unwrap_err();
    assert_eq!(refusal.code, "InvalidInput");
    assert_eq!(refusal.message, "local Sandbox record labels");
    // an item without its key is refused
    let broken = DaemonRecord::from_record(&value(r#"{"labels":[{"value":"v"}]}"#));
    let refusal = broken.labels().unwrap_err();
    assert_eq!(refusal.code, "InvalidInput");
    // `[{ key, value }]` reads as it is
    let good = DaemonRecord::from_record(&value(r#"{"labels":[{"key":"k","value":"v"}]}"#));
    assert_eq!(
        good.labels().unwrap(),
        vec![("k".to_owned(), "v".to_owned())]
    );
}

#[test]
fn a_started_record_keeps_its_fields_in_place_and_adds_the_rest_last() {
    let native = r#"{"v":1,"name":"t1","project":"p","machine":"macos-host","created":3,"op":{"id":"op-1"},"backend":"process","route":"nfs","runtime_id":"c0","daemon":{"pid":7}}"#;
    let started = Started::read(&value(
        r#"{"sandbox":"t1","name":"lfs-0-t1","platform":"mac","runtime":"process","route":"nfs","runtime_id":"c0"}"#,
    ));
    let record = SandboxRecord::from_record("t1", value(native)).started(&started);
    // the intent is dropped; `image` was not answered and is null
    assert_eq!(
        print(&record.to_record()),
        r#"{"v":1,"name":"t1","project":"p","machine":"macos-host","created":3,"backend":"process","route":"nfs","runtime_id":"c0","daemon":{"pid":7},"id":"t1","platform":"mac","runtime":"process","image":null}"#
    );
}

#[test]
fn a_workspace_record_is_written_in_its_order() {
    let named = WorkspaceRecord::mounted(
        "ab".to_owned(),
        Some("w2"),
        ("api", "shop"),
        ("dev", "/w/2"),
        2,
    );
    let dir = std::env::temp_dir().join(format!("lfs-record-codec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("ab.json");
    named.write(&file).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let created = text.split("\"created\":").nth(1).unwrap().trim_end();
    assert_eq!(
        text.trim_end(),
        format!(
            r#"{{"v":1,"id":"ab","name":"w2","project":"api","store":"shop","branch":"dev","path":"/w/2","namespace":2,"created":{created}"#
        )
    );
    let read = WorkspaceRecord::read(&file).unwrap().unwrap();
    assert_eq!(
        (read.name(), read.path(), read.namespace()),
        (Some("w2"), Some("/w/2"), Some(2))
    );
    let plain =
        WorkspaceRecord::mounted("cd".to_owned(), None, ("api", "shop"), ("dev", "/w/1"), 1);
    plain.write(&file).unwrap();
    assert!(!std::fs::read_to_string(&file).unwrap().contains("\"name\""));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unmount_guard_forceable_rejects_crashed_and_already_forced_records() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::time::Duration;

    let (send, receive) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let dir = std::env::temp_dir().join(format!("lfs-unmount-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ws = dir.join("workspace");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o700)).unwrap();

        let write_rec = |name: &str, text: &str| {
            let p = ws.join(name);
            let bytes = layerfs_protocol::daemon::Answer {
                id: 1,
                reply: layerfs_protocol::daemon::Reply::Sdk(value(text)),
            }
            .encode()
            .unwrap();
            std::fs::write(&p, bytes).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        // 1. Crashed force unmount (state=Unmounting, forced=true, no active lock -> code=Unknown)
        write_rec(
            "01.unmount",
            r#"{"v":1,"state":"Unmounting","startedMs":1,"path":"/w/1","forced":true}"#,
        );
        let r1 = layerfs_sandbox::record::unmount_guard::find_in(&dir, "/w/1")
            .unwrap()
            .unwrap();
        assert_eq!(r1.get_text("code"), Some("Unknown"));
        assert_eq!(r1.get("forced"), Some(&SdkValue::Bool(true)));
        assert!(!layerfs_sandbox::record::unmount_guard::forceable(&r1));

        // 2. Crashed normal unmount (state=Unmounting, forced=false, no active lock -> code=Unknown)
        write_rec(
            "02.unmount",
            r#"{"v":1,"state":"Unmounting","startedMs":1,"path":"/w/2","forced":false}"#,
        );
        let r2 = layerfs_sandbox::record::unmount_guard::find_in(&dir, "/w/2")
            .unwrap()
            .unwrap();
        assert_eq!(r2.get_text("code"), Some("Unknown"));
        assert!(!layerfs_sandbox::record::unmount_guard::forceable(&r2));

        // 3. Completed forced unmount that remained Retained (forced=true, code=Failed)
        write_rec(
            "03.unmount",
            r#"{"v":1,"state":"Retained","startedMs":1,"path":"/w/3","forced":true,"code":"Failed","message":"m","detail":null}"#,
        );
        let r3 = layerfs_sandbox::record::unmount_guard::find_in(&dir, "/w/3")
            .unwrap()
            .unwrap();
        assert!(!layerfs_sandbox::record::unmount_guard::forceable(&r3));

        // 4. Completed normal unmount the daemon answered Retained at Detach
        //    (forced=false, code=Failed, stage=Detach) -> forceable!
        write_rec(
            "04.unmount",
            r#"{"v":1,"state":"Retained","startedMs":1,"path":"/w/4","forced":false,"stage":"Detach","code":"Failed","message":"m","detail":null}"#,
        );
        let r4 = layerfs_sandbox::record::unmount_guard::find_in(&dir, "/w/4")
            .unwrap()
            .unwrap();
        assert!(layerfs_sandbox::record::unmount_guard::forceable(&r4));

        // 5. The same completed `Retained` answer without the daemon's stage:
        //    the machine wrote it after a send/connect failure, so force must
        //    not replace it.
        write_rec(
            "05.unmount",
            r#"{"v":1,"state":"Retained","startedMs":1,"path":"/w/5","forced":false,"code":"Failed","message":"m","detail":null}"#,
        );
        let r5 = layerfs_sandbox::record::unmount_guard::find_in(&dir, "/w/5")
            .unwrap()
            .unwrap();
        assert!(!layerfs_sandbox::record::unmount_guard::forceable(&r5));

        // 6. A version-0 record (no `v`): answered, never forceable.
        write_rec(
            "06.unmount",
            r#"{"state":"Retained","startedMs":1,"path":"/w/6","code":"Failed","message":"m","detail":null}"#,
        );
        let r6 = layerfs_sandbox::record::unmount_guard::find_in(&dir, "/w/6")
            .unwrap()
            .unwrap();
        assert!(!layerfs_sandbox::record::unmount_guard::forceable(&r6));

        // 7. A record from a newer version: answered, never forceable.
        write_rec(
            "07.unmount",
            r#"{"v":2,"state":"Retained","startedMs":1,"path":"/w/7","forced":false,"stage":"Detach","code":"Failed","message":"m","detail":null}"#,
        );
        let r7 = layerfs_sandbox::record::unmount_guard::find_in(&dir, "/w/7")
            .unwrap()
            .unwrap();
        assert!(!layerfs_sandbox::record::unmount_guard::forceable(&r7));

        std::fs::remove_dir_all(dir).unwrap();
        let _ = send.send(());
    });
    receive
        .recv_timeout(Duration::from_secs(5))
        .expect("bounded test timed out");
    worker.join().unwrap();
}

/// §3.1: a create assigns an ordered generation the durable tombstone names.
/// It is a record field only: it does not appear in a call result, and a
/// record from before generations has none.
#[test]
fn a_created_sandbox_records_one_generation_that_round_trips() {
    let home = scratch_home("codec");
    let op = Op::begin("sandbox.create", "create", SdkValue::Null).expect("intent");
    let record = SandboxRecord::creating(&home, "t1", layerfs_home::names::HOST_MACHINE, None, &op)
        .expect("record");
    let generation = record.generation().expect("a generation").to_owned();
    assert!(!generation.is_empty());
    let id = layerfs_home::disk::opened(&home).expect("home").id;
    let (label, _, _) =
        layerfs_history::ordered_token_parts(&generation).expect("a new generation is ordered");
    assert_eq!(label, format!("{id}.sandbox"), "it names the minting home");
    let _ = std::fs::remove_dir_all(&home);
    assert!(record.to_record().get("generation").is_some());

    let read = SandboxRecord::from_record("t1", record.to_record().clone());
    assert_eq!(read.generation(), Some(generation.as_str()));

    // a Sandbox recorded before generations has none, and a write keeps it so
    let old = SandboxRecord::from_record("t1", value(r#"{"name":"t1","machine":"macos-host"}"#));
    assert_eq!(old.generation(), None);
    assert_eq!(
        print(&old.to_record()),
        r#"{"name":"t1","machine":"macos-host"}"#
    );
}

/// A wall clock stepped backwards never mints a generation older than the
/// one the name's tombstone retired: the new value is past the floor.
#[test]
fn a_generation_is_minted_past_the_retired_one_after_a_backwards_clock() {
    use layerfs_sandbox::record::SandboxTombstone;
    let home = scratch_home("floor");
    let id = layerfs_home::disk::opened(&home).expect("home").id;
    // A retirement minted far in the future, as a clock stepped back after.
    let future = format!("p1:{id}.sandbox:{:016}:aa", u64::MAX / 4);
    SandboxTombstone {
        name: "t1".to_owned(),
        machine: layerfs_home::names::HOST_MACHINE.to_owned(),
        generation: future.clone(),
        retired_ms: 0,
    }
    .write(&home)
    .expect("tombstone");
    let op = Op::begin("sandbox.create", "create", SdkValue::Null).expect("intent");
    let record = SandboxRecord::creating(&home, "t1", layerfs_home::names::HOST_MACHINE, None, &op)
        .expect("record");
    let generation = record.generation().expect("a generation");
    assert_eq!(
        layerfs_history::compare_place(&future, generation),
        layerfs_history::PlaceOrder::RecordedOlder,
        "{generation} follows {future}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// A mount record round-trips the caller it was written with; one from
/// before the field reads `caller: None`.
#[test]
fn a_workspace_record_round_trips_its_caller() {
    let dir = std::env::temp_dir().join(format!("lfs-record-caller-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("ab.json");
    let made = WorkspaceRecord::mounted_by(
        "ab".to_owned(),
        Some("w2"),
        ("api", "shop"),
        ("dev", "/w/2"),
        2,
        Some("dsh_0123456789abcdef0123456789abcdef"),
    );
    made.write(&file).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains(r#""caller":"dsh_0123456789abcdef0123456789abcdef""#),
        "{text}"
    );
    let read = WorkspaceRecord::read(&file).unwrap().unwrap();
    assert_eq!(read.caller(), Some("dsh_0123456789abcdef0123456789abcdef"));
    // a write of the record as read keeps the field in place
    let again = dir.join("again.json");
    read.write(&again).unwrap();
    assert_eq!(std::fs::read_to_string(&again).unwrap(), text);

    // a record of an earlier build, written without the field
    let plain =
        WorkspaceRecord::mounted("cd".to_owned(), None, ("api", "shop"), ("dev", "/w/1"), 1);
    plain.write(&file).unwrap();
    assert!(!std::fs::read_to_string(&file).unwrap().contains("caller"));
    let read = WorkspaceRecord::read(&file).unwrap().unwrap();
    assert_eq!(read.caller(), None);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An exec record round-trips its caller; one from before the field (or
/// with none) reads `caller: None`, and a cancel rewrite keeps it.
#[test]
fn an_exec_record_round_trips_its_caller() {
    use layerfs_sandbox::exec::id::ExecId;
    use layerfs_sandbox::record::exec::ExecRecord;
    let id = ExecId::parse("e-caller").unwrap();
    let made = ExecRecord::new(&id, "ab12", ("/w/1", Some("w1"))).started_by(
        Some("dsh:s1:t1"),
        Some("dsh_root_task"),
        "CI=1 npm test",
    );
    assert_eq!(made.caller.as_deref(), Some("dsh_root_task"));
    let encoded = made.encode();
    assert_eq!(encoded.get_text("caller"), Some("dsh_root_task"));
    let read = ExecRecord::decode(&encoded).unwrap();
    assert_eq!(read.caller.as_deref(), Some("dsh_root_task"));
    // shown for `sandbox.get` and `workspace list` carries it too
    assert_eq!(read.shown().get_text("caller"), Some("dsh_root_task"));

    // a record an earlier build wrote, without the field
    let old = r#"{"v":1,"id":"e1","workspace":"ab12","path":"/w/1","name":null,"owner":{"pid":3},"route":"local","stop":null,"started":5}"#;
    let read = ExecRecord::decode(&value(old)).unwrap();
    assert_eq!(read.caller, None);
    assert_eq!(read.encode().get("caller"), None);
    assert_eq!(read.shown().get("caller"), Some(&SdkValue::Null));
}

#[test]
fn layout_four_worker_and_half_created_records_are_outdated() {
    // a layout-4 worker record: environment + runtime_id, deliberately no id
    let worker = SandboxRecord::from_record(
        "s1",
        value(r#"{"layout":4,"runtime_id":"c0","environment":{"runtime":"process","name":"d1"}}"#),
    );
    assert!(!worker.current());
    assert!(worker.outdated());
    // a layout-4 create interrupted before writing its id: the same shape
    let half = SandboxRecord::from_record("s1", value(r#"{"layout":4,"runtime_id":"c0"}"#));
    assert!(!half.current());
    assert!(half.outdated());
    // a layout-4 claim with no runtime yet is not a started record
    let claim = SandboxRecord::from_record("s1", value(r#"{"layout":4}"#));
    assert!(!claim.outdated());
}

#[test]
fn finishing_a_remote_create_updates_an_interrupted_claims_layout() {
    let claim = SandboxRecord::from_record(
        "work",
        value(r#"{"layout":4,"name":"work","machine":"docker","generation":"prior"}"#),
    );
    let answer = Started::read(&value(
        r#"{"sandbox":"work","runtime":"namespaces","runtime_id":"ab"}"#,
    ));
    let record = claim.started(&answer);
    assert!(record.current());
    assert!(!record.outdated());
    assert_eq!(record.id(), Some("work"));
    assert_eq!(record.generation(), Some("prior"));
}
