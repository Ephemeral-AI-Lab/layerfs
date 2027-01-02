//! Final replace heads check and local remove proof under one held Store X,
//! proven at the exact `flock`/`sweep` syscall boundary with a ptrace-stopped
//! child (zero timing races or sleeps), plus held-Session Store S refusals.
#![cfg(target_os = "linux")]

use layerfs_content::ObjectId;
use layerfs_history::records::StackInitialization;
use layerfs_history::{HistoryCatalog, HistoryName, LayerStackId};
use layerfs_home::disk::{layout, paths};
use layerfs_home::names::StoreName;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::backend::sqlite::remove::remove;
use layerfs_store::backup::copy::link::StoreLink;
use layerfs_store::backup::jobs::restore;
use layerfs_store::LEASES;
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

static NEXT: AtomicU64 = AtomicU64::new(0);
const ROLE_ENV: &str = "LFS_PR4A_R3_PTRACE_ROLE";
const HOME_ENV: &str = "LFS_PR4A_R3_PTRACE_HOME";
const PTRACE_GET_SYSCALL_INFO: libc::c_uint = 0x420e;

fn make_home(tag: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!(
        "layerfs-r3-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&home);
    layout::create(&home).unwrap();
    fs::canonicalize(home).unwrap()
}

fn ptrace_call(req: libc::c_uint, pid: i32, addr: usize, data: usize) -> libc::c_long {
    // SAFETY: caller supplies a valid request for our traced child `pid` and
    // valid in/out buffer address in `addr`/`data` as the request requires.
    unsafe {
        libc::ptrace(
            req,
            pid as libc::pid_t,
            addr as *mut libc::c_void,
            data as *mut libc::c_void,
        )
    }
}

fn wait_one(tid: i32) -> libc::c_int {
    let mut status = 0;
    // SAFETY: `tid` is our own ptrace-attached thread and `status` is valid memory.
    let w = unsafe { libc::waitpid(tid, &mut status, libc::__WALL) };
    assert!(
        w > 0,
        "waitpid({tid}) failed: {}",
        std::io::Error::last_os_error()
    );
    status
}

struct Tracer {
    tid: i32,
}

impl Tracer {
    /// Steps one ptrace event; returns Some((is_entry, nr, args)) for syscall stops.
    fn step(&mut self, mut signal: i32) -> Option<(bool, u64, [u64; 4])> {
        loop {
            ptrace_call(libc::PTRACE_SYSCALL, self.tid, 0, signal as usize);
            signal = 0;
            let status = wait_one(self.tid);
            if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
                return None;
            }
            if libc::WIFSTOPPED(status) {
                let s = libc::WSTOPSIG(status);
                if s == (libc::SIGTRAP | 0x80) {
                    let mut buf = [0u8; 88];
                    let n = ptrace_call(
                        PTRACE_GET_SYSCALL_INFO,
                        self.tid,
                        88,
                        buf.as_mut_ptr() as usize,
                    );
                    assert!(n > 0, "PTRACE_GET_SYSCALL_INFO failed");
                    let u64_at =
                        |off: usize| u64::from_ne_bytes(buf[off..off + 8].try_into().unwrap());
                    let args = [u64_at(32), u64_at(40), u64_at(48), u64_at(56)];
                    return Some((buf[0] == 1, u64_at(24), args));
                }
                if s != libc::SIGTRAP {
                    signal = s;
                }
            }
        }
    }

    fn resume_to_exit(&mut self) {
        let mut signal = 0;
        loop {
            ptrace_call(libc::PTRACE_CONT, self.tid, 0, signal as usize);
            signal = 0;
            let status = wait_one(self.tid);
            if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
                assert!(
                    libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                    "traced child did not exit 0: status={status:#x}"
                );
                return;
            }
            if libc::WIFSTOPPED(status) {
                let s = libc::WSTOPSIG(status);
                if s != libc::SIGTRAP {
                    signal = s;
                }
            }
        }
    }
}

struct ChildGuard {
    child: Option<Child>,
    tid: i32,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            ptrace_call(libc::PTRACE_DETACH, self.tid, 0, libc::SIGKILL as usize);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_traced(test_name: &str, role: &str, home: &Path) -> (ChildGuard, Tracer) {
    let (parent_sock, child_sock) = std::os::unix::net::UnixStream::pair().unwrap();
    parent_sock
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let child_fd: std::os::fd::OwnedFd = child_sock.into();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(ROLE_ENV, role)
        .env(HOME_ENV, home)
        .stdin(Stdio::from(child_fd))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(parent_sock).read_line(&mut line).unwrap();
    let tid: i32 = line.trim().parse().expect("child sent gettid line");
    let guard = ChildGuard {
        child: Some(child),
        tid,
    };
    let status = wait_one(tid);
    assert!(
        libc::WIFSTOPPED(status),
        "child stopped with SIGSTOP first: {status:#x}"
    );
    assert_eq!(
        ptrace_call(
            libc::PTRACE_SETOPTIONS,
            tid,
            0,
            libc::PTRACE_O_TRACESYSGOOD as usize,
        ),
        0
    );
    (guard, Tracer { tid })
}

fn fd_path(tid: i32, fd: i32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{tid}/fd/{fd}")).ok()
}

fn is_store_lock_fd(tid: i32, fd: i32, lock_file: &Path) -> bool {
    fd_path(tid, fd).as_deref() == Some(lock_file)
}

/// Stops at syscall entry of the Store X `flock(LOCK_EX|LOCK_NB)` on `<db>.lock`.
fn stop_at_store_x_flock(tracer: &mut Tracer, db: &Path) {
    let lock_file = PathBuf::from(format!("{}.lock", db.display()));
    loop {
        let Some((entry, nr, args)) = tracer.step(0) else {
            panic!(
                "child exited before Store X flock on {}",
                lock_file.display()
            );
        };
        if entry && nr == libc::SYS_flock as u64 {
            let op = args[1] as libc::c_int;
            if (op & (libc::LOCK_EX | libc::LOCK_NB)) == (libc::LOCK_EX | libc::LOCK_NB)
                && is_store_lock_fd(tracer.tid, args[0] as i32, &lock_file)
            {
                return;
            }
        }
    }
}

fn child_enter_trace(home: &Path) {
    // SAFETY: single-threaded intent only to report kernel tid to parent pipe
    // (`stdin` socketpair fd 0) then stop for PTRACE_TRACEME.
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
    let text = format!("{tid}\n");
    let n = unsafe { libc::write(0, text.as_ptr().cast(), text.len()) };
    assert_eq!(n as usize, text.len(), "child tid write");
    assert_eq!(
        ptrace_call(libc::PTRACE_TRACEME, 0, 0, 0),
        0,
        "PTRACE_TRACEME"
    );
    unsafe { libc::raise(libc::SIGSTOP) };
    let _ = home;
}

fn commit_new_stack(home: &Path, store: &str, tag: u8) -> [u8; 32] {
    let db = paths::store_file(home, store);
    let rec = StoreRecord::of(home, store).unwrap();
    let id = layerfs_store::admin::record::identity::identity_in(&rec).unwrap();
    let handles = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(&db).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &id.binding,
        id.cursor_key,
    )
    .expect("cooperating open_writable succeeds before X flock is issued");
    handles
        .history
        .initialize_layerstack(&StackInitialization {
            stack: LayerStackId::from_authority([tag; 16]),
            name: HistoryName::new(&format!("stack-{tag}")).unwrap(),
            scope: ObjectId::for_bytes(format!("scope-{tag}").as_bytes()),
            profile: ObjectId::for_bytes(format!("profile-{tag}").as_bytes()),
            genesis_root: ObjectId::for_bytes(format!("genesis-{tag}").as_bytes()),
            logical: u64::from(tag),
        })
        .expect("new head commits");
    drop(handles); // last connection close checkpoints and removes -wal/-shm
    layerfs_store::backup::copy::heads::heads(&db).unwrap()
}

fn write_child_result(home: &Path, text: &str) {
    fs::write(home.join("result.txt"), text).unwrap();
}

fn prepare_replace(home: &Path) -> ([u8; 32], PathBuf) {
    create(home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let file = paths::store_file(home, "shop");
    let linked_heads = layerfs_store::backup::copy::heads::heads(&file).unwrap();
    let rec = StoreRecord::of(home, "shop").unwrap();
    let link = StoreLink::new(
        "shop-backup",
        "restore",
        fs::metadata(&file).unwrap().len(),
        &[0u8; 32],
        Some(&linked_heads),
    );
    rec.with_link("bucket", &link).write(home).unwrap();
    let staged = home.join("staged-old.sqlite");
    fs::copy(&file, &staged).unwrap();
    (linked_heads, staged)
}

#[test]
fn restore_replace_heads_checked_under_store_x() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    const TEST: &str = "final_proof_locks::restore_replace_heads_checked_under_store_x";
    let role = std::env::var(ROLE_ENV);
    if let Ok(role) = role {
        let home = PathBuf::from(std::env::var(HOME_ENV).unwrap());
        child_enter_trace(&home);
        assert_eq!(role, "restore_x");
        let rec = StoreRecord::of(&home, "shop").unwrap();
        let staged = home.join("staged-old.sqlite");
        match restore::install(&home, "shop", "bucket", Some(&rec), &rec, &staged, LEASES) {
            Ok(()) => write_child_result(&home, "OK"),
            Err(e) => write_child_result(&home, &format!("ERR:{}", e.code)),
        }
        return;
    }

    let home = make_home("restore-x");
    let (linked_heads, staged) = prepare_replace(&home);
    let file = paths::store_file(&home, "shop");
    let (mut guard, mut tracer) = spawn_traced(TEST, "restore_x", &home);
    stop_at_store_x_flock(&mut tracer, &file);

    // Child is frozen at store_x flock syscall entry: replaceable's pre-X
    // checks already passed. A cooperating writer commits and closes now.
    let new_digest = commit_new_stack(&home, "shop", 7);
    assert_ne!(new_digest, linked_heads, "commit changed Store heads");
    assert_eq!(
        layerfs_store::backup::copy::heads::heads(&file).unwrap(),
        new_digest,
        "writer closed cleanly with new heads durable on main file"
    );

    tracer.resume_to_exit();
    let _ = guard.child.take().unwrap().wait();
    let result = fs::read_to_string(home.join("result.txt")).unwrap();
    assert_eq!(
        result, "ERR:Conflict",
        "replace must refuse Conflict from heads check under held Store X, never overwrite new Commit"
    );
    assert_eq!(
        layerfs_store::backup::copy::heads::heads(&file).unwrap(),
        new_digest,
        "new Commit survives on destination"
    );
    assert!(
        staged.is_file(),
        "staged old Store not linked over new Store"
    );
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn local_remove_rechecks_proof_under_store_x() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    const TEST: &str = "final_proof_locks::local_remove_rechecks_proof_under_store_x";
    if let Ok(role) = std::env::var(ROLE_ENV) {
        let home = PathBuf::from(std::env::var(HOME_ENV).unwrap());
        child_enter_trace(&home);
        assert_eq!(role, "remove");
        match remove(&home, "shop", LEASES) {
            Ok(v) => write_child_result(
                &home,
                &format!("OK:{}", v.get_text("outcome").unwrap_or("?")),
            ),
            Err(e) => write_child_result(&home, &format!("ERR:{}", e.code)),
        }
        return;
    }

    let home = make_home("remove-x");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let _ = fs::remove_file(paths::store_steps_lock(&home, "shop"));
    let file = paths::store_file(&home, "shop");
    let (mut guard, mut tracer) = spawn_traced(TEST, "remove", &home);
    stop_at_store_x_flock(&mut tracer, &file);

    // Child is frozen at removal_x_guard's flock syscall entry. Local proof
    // must be verified after this X is granted, not before.
    let new_digest = commit_new_stack(&home, "shop", 9);
    tracer.resume_to_exit();
    let _ = guard.child.take().unwrap().wait();
    let result = fs::read_to_string(home.join("result.txt")).unwrap();
    assert!(
        result.starts_with("ERR:"),
        "local Store change between early proof and final X must refuse, got {result}"
    );
    assert!(file.is_file(), "changed local Store file not deleted");
    assert_eq!(
        layerfs_store::backup::copy::heads::heads(&file).unwrap(),
        new_digest,
        "new Commit survives refused local removal"
    );
    fs::remove_dir_all(&home).unwrap();
}

struct ModeGuard(PathBuf);

impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

#[test]
fn local_remove_propagates_non_notfound_dir_error() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    const TEST: &str = "final_proof_locks::local_remove_propagates_non_notfound_dir_error";
    if let Ok(role) = std::env::var(ROLE_ENV) {
        assert_eq!(role, "remove");
        let home = PathBuf::from(std::env::var(HOME_ENV).unwrap());
        child_enter_trace(&home);
        match remove(&home, "shop", LEASES) {
            Ok(v) => write_child_result(
                &home,
                &format!("OK:{}", v.get_text("outcome").unwrap_or("?")),
            ),
            Err(e) => write_child_result(&home, &format!("ERR:{}", e.code)),
        }
        return;
    }
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skip permission-denied dir stat test under uid 0");
        return;
    }

    let home = make_home("remove-eacces");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let _ = fs::remove_file(paths::store_steps_lock(&home, "shop"));
    // Nameless folder with non-lock content: `named` NotFound sets counted=false
    // and sweep skips removing it after taking and releasing its `lock`, so its
    // `lock` flock(LOCK_UN) runs once per sweep and sweep returns 0 each time.
    let sig_dir = home.join("store/.restore-r3signal");
    fs::create_dir(&sig_dir).unwrap();
    fs::write(sig_dir.join("lock"), b"").unwrap();
    fs::write(sig_dir.join("extra"), b"keep").unwrap();
    let sig_lock = sig_dir.join("lock");
    let store_root = home.join("store");
    let dir = paths::store_dir(&home, "shop");

    let (mut guard, mut tracer) = spawn_traced(TEST, "remove", &home);
    let mut unlock_seen = 0;
    loop {
        let Some((entry, nr, args)) = tracer.step(0) else {
            panic!("child exited before finish sweep unlock");
        };
        if entry
            && nr == libc::SYS_flock as u64
            && args[1] == libc::LOCK_UN as u64
            && is_store_lock_fd(tracer.tid, args[0] as i32, &sig_lock)
        {
            unlock_seen += 1;
            if unlock_seen == 2 {
                // Step once to exit of this LOCK_UN: folder untouched, sweep
                // about to return 0 with nothing left to look up in store/.
                let (is_entry, _, _) = tracer.step(0).expect("LOCK_UN exit stop");
                assert!(!is_entry, "expected syscall exit stop");
                break;
            }
        }
    }

    fs::set_permissions(&store_root, fs::Permissions::from_mode(0o400)).unwrap();
    let perm_guard = ModeGuard(store_root.clone());
    tracer.resume_to_exit();
    let _ = guard.child.take().unwrap().wait();
    drop(perm_guard);

    let result = fs::read_to_string(home.join("result.txt")).unwrap();
    assert!(
        result.starts_with("ERR:"),
        "EACCES on dir metadata must return error, never outcome removed: {result}"
    );
    assert!(dir.is_dir(), "Store directory still present");
    assert!(
        layerfs_store::admin::record::store::StoreRecord::read(&home, "shop")
            .unwrap()
            .is_some(),
        "Store record still present (not reported removed)"
    );
    assert!(
        paths::store_file(&home, "shop").is_file(),
        "store.sqlite still present"
    );
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn restore_replace_refuses_open_session_store_s() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = make_home("restore-s-refuse");
    let (linked_heads, staged) = prepare_replace(&home);
    let file = paths::store_file(&home, "shop");
    let rec = StoreRecord::of(&home, "shop").unwrap();
    let id = layerfs_store::admin::record::identity::identity_in(&rec).unwrap();
    let session = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(&file).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &id.binding,
        id.cursor_key,
    )
    .unwrap();
    let refused = restore::install(&home, "shop", "bucket", Some(&rec), &rec, &staged, LEASES);
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.code == "Busy" || e.code == "InUse"),
        "open Session holding Store S refuses replace before replacement: {refused:?}"
    );
    assert_eq!(
        layerfs_store::backup::copy::heads::heads(&file).unwrap(),
        linked_heads,
        "destination unchanged while Session S held"
    );
    assert!(staged.is_file());
    drop(session);
    restore::install(&home, "shop", "bucket", Some(&rec), &rec, &staged, LEASES)
        .expect("replace succeeds after Session closes");
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn local_remove_refuses_session_store_s() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = make_home("remove-s-refuse");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let _ = fs::remove_file(paths::store_steps_lock(&home, "shop"));
    let file = paths::store_file(&home, "shop");
    let dir = paths::store_dir(&home, "shop");
    let rec = StoreRecord::of(&home, "shop").unwrap();
    let id = layerfs_store::admin::record::identity::identity_in(&rec).unwrap();
    let session = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(&file).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &id.binding,
        id.cursor_key,
    )
    .unwrap();
    let before = layerfs_store::backup::copy::heads::heads(&file).unwrap();
    let refused = remove(&home, "shop", LEASES);
    assert!(
        refused.is_err(),
        "local remove refuses while Session holds S: {refused:?}"
    );
    assert!(
        file.is_file() && dir.is_dir(),
        "Store survives refused remove"
    );
    assert_eq!(
        layerfs_store::backup::copy::heads::heads(&file).unwrap(),
        before,
        "Store data untouched"
    );
    drop(session);
    remove(&home, "shop", LEASES).expect("local remove succeeds after Session closes");
    assert!(!dir.exists());
    fs::remove_dir_all(&home).unwrap();
}

fn nameless_machine_store(home: &Path) {
    create(home, &StoreName::parse("shop").unwrap(), None).unwrap();
    layerfs_home::record::file::write_entity(
        &paths::machine_record(home, "old"),
        &layerfs_protocol::sdk::SdkValue::map([
            ("name", layerfs_protocol::sdk::SdkValue::text("old")),
            ("platform", layerfs_protocol::sdk::SdkValue::text("lima")),
            ("state", layerfs_protocol::sdk::SdkValue::text("running")),
        ]),
    )
    .unwrap();
    let rec = StoreRecord::of(home, "shop").unwrap();
    let mut fields = match rec.to_record().clone() {
        layerfs_protocol::sdk::SdkValue::Map(fields) => fields,
        _ => panic!("record is map"),
    };
    fields.retain(|(k, _)| k != "machine" && k != "leftovers");
    fields.push((
        "machine".to_owned(),
        layerfs_protocol::sdk::SdkValue::text("old"),
    ));
    fields.push((
        "leftovers".to_owned(),
        layerfs_protocol::sdk::SdkValue::List(vec![]),
    ));
    layerfs_home::record::file::write_entity(
        &paths::store_record(home, "shop"),
        &layerfs_protocol::sdk::SdkValue::Map(fields),
    )
    .unwrap();
}

#[test]
fn nameless_remove_rechecks_copy_or_absent_under_store_x() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    const TEST: &str = "final_proof_locks::nameless_remove_rechecks_copy_or_absent_under_store_x";
    if let Ok(role) = std::env::var(ROLE_ENV) {
        let home = PathBuf::from(std::env::var(HOME_ENV).unwrap());
        child_enter_trace(&home);
        assert_eq!(role, "remove");
        match remove(&home, "shop", LEASES) {
            Ok(v) => write_child_result(
                &home,
                &format!("OK:{}", v.get_text("outcome").unwrap_or("?")),
            ),
            Err(e) => write_child_result(
                &home,
                &format!("ERR:{}:{}", e.code, e.detail.get("cause").is_some()),
            ),
        }
        return;
    }

    // Phase 1 (`absent` branch): `store.sqlite` absent before X; a fresh Store
    // file with a new committed head appears before X is granted.
    let home = make_home("nameless-absent-x");
    nameless_machine_store(&home);
    let file = paths::store_file(&home, "shop");
    let saved = home.join("saved-fresh.sqlite");
    fs::copy(&file, &saved).unwrap();
    {
        let rec = StoreRecord::of(&home, "shop").unwrap();
        let id = layerfs_store::admin::record::identity::identity_in(&rec).unwrap();
        let handles = SqliteHandles::open_writable(
            PersistenceConfig::sqlite(&saved).with_sqlite_profile(SqlitePersistenceProfile::Normal),
            &id.binding,
            id.cursor_key,
        )
        .unwrap();
        handles
            .history
            .initialize_layerstack(&StackInitialization {
                stack: LayerStackId::from_authority([21u8; 16]),
                name: layerfs_history::HistoryName::new("stack-21").unwrap(),
                scope: ObjectId::for_bytes(b"scope-21"),
                profile: ObjectId::for_bytes(b"profile-21"),
                genesis_root: ObjectId::for_bytes(b"genesis-21"),
                logical: 21,
            })
            .unwrap();
        drop(handles);
    }
    let new_digest = layerfs_store::backup::copy::heads::heads(&saved).unwrap();
    fs::remove_file(&file).unwrap();
    assert!(!file.exists());

    let (mut guard, mut tracer) = spawn_traced(TEST, "remove", &home);
    stop_at_store_x_flock(&mut tracer, &file);
    fs::copy(&saved, &file).unwrap();
    tracer.resume_to_exit();
    let _ = guard.child.take().unwrap().wait();
    let result = fs::read_to_string(home.join("result.txt")).unwrap();
    assert_eq!(
        result, "ERR:Conflict:false",
        "absent proof must re-run under held removal X and refuse directly (not unfinished)"
    );
    assert!(file.is_file(), "new Store file placed before X survives");
    assert_eq!(
        layerfs_store::backup::copy::heads::heads(&file).unwrap(),
        new_digest,
        "new head remains readable after refused nameless remove"
    );
    assert!(
        StoreRecord::read(&home, "shop").unwrap().is_some(),
        "Store record stays after refused nameless remove"
    );
    fs::remove_dir_all(&home).unwrap();

    // Phase 2 (`check_delete` branch): proven local `store_copy` leftover
    // passes pre-X check, then a writer commits a new head before X.
    let home = make_home("nameless-copy-x");
    let file = paths::store_file(&home, "shop");
    nameless_machine_store(&home);
    let host = layerfs_home::names::HOST_MACHINE;
    let rec = StoreRecord::of(&home, "shop").unwrap();
    let mut fields = match rec.to_record().clone() {
        layerfs_protocol::sdk::SdkValue::Map(fields) => fields,
        _ => panic!("record is map"),
    };
    fields.retain(|(k, _)| k != "leftovers");
    fields.push((
        "leftovers".to_owned(),
        layerfs_protocol::sdk::SdkValue::List(vec![layerfs_protocol::sdk::SdkValue::map([
            ("kind", layerfs_protocol::sdk::SdkValue::text("store_copy")),
            ("on", layerfs_protocol::sdk::SdkValue::text(host)),
            ("by", layerfs_protocol::sdk::SdkValue::text("op-gone")),
            ("at", layerfs_protocol::sdk::SdkValue::Int(1)),
        ])]),
    ));
    layerfs_home::record::file::write_entity(
        &paths::store_record(&home, "shop"),
        &layerfs_protocol::sdk::SdkValue::Map(fields),
    )
    .unwrap();
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    let frame = StepFrame {
        store: "shop".to_owned(),
        store_record: Some(StoreRecord::of(&home, "shop").unwrap().to_record().clone()),
        step: StoreStep::Snapshot,
    }
    .placement("op-gone");
    layerfs_store::backend::sqlite::step_run::run(&home, &frame).unwrap();

    let (mut guard, mut tracer) = spawn_traced(TEST, "remove", &home);
    stop_at_store_x_flock(&mut tracer, &file);
    let committed_digest = commit_new_stack(&home, "shop", 23);
    tracer.resume_to_exit();
    let _ = guard.child.take().unwrap().wait();
    let result = fs::read_to_string(home.join("result.txt")).unwrap();
    assert_eq!(
        result, "ERR:Conflict:false",
        "check_delete must re-run under held removal X and return its direct Conflict refusal"
    );
    assert!(
        file.is_file(),
        "changed local Store file survives refused nameless remove"
    );
    assert_eq!(
        layerfs_store::backup::copy::heads::heads(&file).unwrap(),
        committed_digest,
        "new Commit survives refused nameless check_delete"
    );
    fs::remove_dir_all(&home).unwrap();
}
