//! Windows record and lock coverage in an isolated, private temp folder.
#![cfg(windows)]
use layerfs_home::{
    disk::{self, read_record, write_record},
    lock::{entity, home},
    log::{
        calls,
        tail::{Backward, Identity, CHUNK},
    },
    record::{
        file::{with_field, write_entity},
        generation,
        intent::{Op, Standing},
    },
};
use layerfs_protocol::sdk::SdkValue;
use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

fn area(case: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("lf-home-{}-{case}", std::process::id()));
    fs::create_dir(&path).unwrap();
    path
}

#[test]
fn home_records_move_once_and_a_blocked_rename_keeps_both_files() {
    let base = area("records");
    let root = base.join("home");
    let first = disk::ensure(&root).unwrap();
    assert_eq!(first.id, disk::ensure(&root).unwrap().id);
    let path = root.join("machine").join("local").join("record.json");
    assert!(read_record(&path).unwrap().is_none());
    let data = |x| {
        SdkValue::map([
            ("name", SdkValue::text(x)),
            ("bytes", SdkValue::Bytes(vec![0, 254, 255])),
        ])
    };
    assert_eq!(generation::read(&root), 0);
    write_entity(&path, &data("first")).unwrap();
    assert_eq!(generation::read(&root), 1);
    let held = OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&path)
        .unwrap();
    let err = write_entity(&path, &data("not published")).unwrap_err();
    let remain = Path::new(err.detail.get_text("NOT_CLEANED").unwrap());
    assert_eq!(remain.parent(), path.parent());
    assert_eq!(
        read_record(remain).unwrap(),
        Some(disk::versioned(&data("not published")))
    );
    assert_eq!(generation::read(&root), 1);
    assert_eq!(
        read_record(&path).unwrap(),
        Some(disk::versioned(&data("first")))
    );
    drop(held);
    write_entity(&path, &data("next")).unwrap();
    assert_eq!(generation::read(&root), 2);
    assert_eq!(
        read_record(&path).unwrap(),
        Some(disk::versioned(&data("next")))
    );
    assert!(remain.is_file());
    fs::write(generation::file(&root), b"unknown").unwrap();
    generation::moved(&root);
    assert_eq!(fs::read(generation::file(&root)).unwrap(), b"unknown");
}

#[test]
fn stops_and_invalid_paths_leave_no_parent_or_named_stream() {
    let tmp = area("admission");
    let dir = tmp.join("missing");
    let stop = AtomicBool::new(true);
    assert_eq!(
        home::take_stoppable(&dir, Some(&stop)).unwrap_err().code,
        "Stopped"
    );
    assert_eq!(
        entity::take_current_stoppable(&dir.join("lock"), Duration::ZERO, "held", Some(&stop))
            .unwrap_err()
            .code,
        "Stopped"
    );
    for part in [
        "a:b",
        "NUL",
        "com1.lock",
        "alias. ",
        "..\\elsewhere",
        "CONOUT$",
    ] {
        assert!(
            write_record(&dir.join(part), &SdkValue::Null).is_err(),
            "{part}"
        );
        assert!(entity::take_current_making(&dir.join(part), Duration::ZERO, "held").is_err());
    }
    assert!(!dir.exists());
    assert!(
        entity::take_current_making(Path::new("relative.lock"), Duration::ZERO, "held").is_err()
    );
    assert!(
        entity::take_current_making(Path::new(r"\\server\share\lock"), Duration::ZERO, "held")
            .is_err()
    );
    assert!(disk::filesystem(&tmp).is_err());
    assert!(disk::traversable(&tmp, &dir).is_err());
}

#[test]
fn exclusive_entity_pins_its_container_and_refuses_unproven_removal() {
    let tmp = area("entity");
    let dir = tmp.join("machine").join("name");
    let path = dir.join("start.lock");
    let held = entity::take_current_making(&path, Duration::ZERO, "busy").unwrap();
    assert_eq!(
        entity::take(&path, Duration::ZERO, "busy")
            .unwrap_err()
            .code,
        "Unavailable"
    );
    assert!(fs::rename(&dir, tmp.join("other")).is_err());
    assert!(fs::rename(&path, dir.join("other")).is_err());
    assert_eq!(held.is_current(&path).unwrap_err().code, "Unsupported");
    assert!(held
        .remove(&path)
        .unwrap_err()
        .message
        .contains("NOT_CLEANED"));
    assert!(path.is_file());
    drop(entity::take_current(&path, Duration::ZERO, "busy").unwrap());
}

#[test]
fn uncertain_owner_cannot_be_reclaimed_even_on_pid_reuse() {
    let mine = Op::begin("workspace.mount", "claim", SdkValue::Null).unwrap();
    assert!(mine.mine());
    assert_eq!(mine.standing(), Standing::Running);
    let foreign = with_field(
        mine.to_record().clone(),
        "owner",
        SdkValue::map([
            ("pid", SdkValue::Int(i64::from(std::process::id()))),
            ("incarnation", SdkValue::text("a different process")),
        ]),
    );
    let foreign = Op::decode(&foreign).unwrap();
    assert!(!foreign.mine());
    assert!(!foreign.owner_gone());
    assert_eq!(foreign.standing(), Standing::Unresolved);
    assert_eq!(
        foreign
            .blocks("sandbox", "example", "sandbox get", "sandbox clear")
            .unwrap_err()
            .code,
        "Unresolved"
    );
    mine.end_in_process();
    assert_eq!(mine.standing(), Standing::Stale);
    assert_eq!(foreign.standing(), Standing::Unresolved);
    Op::clear_ended_in_process(mine.id());
    assert_eq!(
        mine.clone().as_uncertain().unowned().standing(),
        Standing::Unresolved
    );
    assert_eq!(mine.unowned().standing(), Standing::Stale);
}

#[test]
fn credentials_are_refused_before_creating_a_folder() {
    use layerfs_home::secret::{keys, saved};
    let tmp = area("credentials");
    let root = tmp.join("must-not-exist");
    let opaque = SdkValue::text("private sentinel");
    let refusal = saved::save_secret(&root, "auth", "example", &opaque).unwrap_err();
    assert_eq!(refusal.code, "Unsupported");
    assert!(!refusal.message.contains("private sentinel"));
    assert_eq!(
        keys::save_daemon_keys(&root, &opaque).unwrap_err().code,
        "Unsupported"
    );
    assert_eq!(
        saved::remove_secret(&root, "auth", "example")
            .unwrap_err()
            .code,
        "Unsupported"
    );
    assert!(!root.exists());
}

#[test]
fn log_reads_cross_chunks_but_offer_no_unverified_identity() {
    let root = area("log");
    disk::ensure(&root).unwrap();
    calls::append(
        &root,
        &SdkValue::map([("call", SdkValue::text("home.get"))]),
    );
    let path = disk::paths::calls_file(&root);
    let record = fs::read_to_string(&path).unwrap();
    assert!(record.contains("home.get"));
    assert_eq!(calls::reset(&root).unwrap_err().code, "Unsupported");
    assert_eq!(fs::read_to_string(&path).unwrap(), record);
    let path = root.join("raw.log");
    let middle = "q".repeat(CHUNK as usize + 23);
    fs::write(&path, format!("one\n{middle}\nlast\n")).unwrap();
    let file = File::open(&path).unwrap();
    let n = file.metadata().unwrap().len();
    assert_eq!(
        Identity::of(&file).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    let mut reader = Backward::new(&file, n);
    assert_eq!(reader.next_line().unwrap(), Some((n - 5, b"last".to_vec())));
    assert_eq!(reader.next_line().unwrap(), Some((4, middle.into_bytes())));
    assert_eq!(reader.next_line().unwrap(), Some((0, b"one".to_vec())));
    assert_eq!(reader.next_line().unwrap(), None);
    assert_eq!(
        Backward::new(&file, n + 1).next_line().unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
}

#[test]
fn reparse_points_are_refused_at_the_leaf_and_above_it() {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let tmp = area("reparse");
    let real = tmp.join("owner");
    fs::create_dir(&real).unwrap();
    let marker = real.join("kept");
    fs::write(&marker, b"keep").unwrap();
    let folder = tmp.join("alias");
    symlink_dir(&real, &folder).unwrap();
    let leaf = tmp.join("record.json");
    symlink_file(&marker, &leaf).unwrap();
    for path in [folder.join("record.json"), leaf.clone()] {
        assert!(entity::take_current_making(&path, Duration::ZERO, "held").is_err());
        assert!(write_record(&path, &SdkValue::Null).is_err());
        assert!(read_record(&path).is_err());
    }
    assert!(fs::symlink_metadata(&leaf).unwrap().is_symlink());
    assert_eq!(fs::read(marker).unwrap(), b"keep");
    assert_eq!(fs::read_dir(real).unwrap().count(), 1);
}

fn run_child(path: &Path, arg: &str) -> i32 {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_companion", "--ignored"])
        .env("LOCK_CASE", arg)
        .env("LOCK_CASE_ROOT", path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(code) = child.try_wait().unwrap() {
            return code.code().unwrap();
        }
        if Instant::now() >= until {
            let _ = child.kill();
            panic!("Windows lock companion did not exit")
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "only spawned by nested_home_lock_blocks_another_process_until_last_release"]
fn lock_companion() {
    let dir = PathBuf::from(std::env::var_os("LOCK_CASE_ROOT").unwrap());
    assert!(dir.starts_with(std::env::temp_dir()));
    let taken = home::take(&dir);
    match std::env::var("LOCK_CASE").unwrap().as_str() {
        "contend" => {
            assert_eq!(taken.unwrap_err().code, "Unavailable");
            std::process::exit(34)
        }
        "abrupt" => {
            let _guard = taken.unwrap();
            std::process::exit(35)
        }
        _ => panic!("unexpected child request"),
    }
}

#[test]
fn nested_home_lock_blocks_another_process_until_last_release() {
    let dir = area("home");
    let first = home::take(&dir).unwrap();
    let second = home::take(&dir).unwrap();
    drop(first);
    let other = dir.clone();
    assert_eq!(
        std::thread::spawn(move || home::take(&other).unwrap_err().code)
            .join()
            .unwrap(),
        "Unavailable"
    );
    assert_eq!(run_child(&dir, "contend"), 34);
    drop(second);
    assert_eq!(run_child(&dir, "abrupt"), 35);
    let _guard = home::take(&dir).unwrap();
    assert!(dir.join("layerfs.lock").is_file());
}
