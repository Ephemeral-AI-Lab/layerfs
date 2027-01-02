//! Physical Store, Project and Branch `flock` lifetime, custody, fork/exec,
//! subprocess kill, path identity, direct/read-only and lock bounds tests.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use crate::support;
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::upgrade::{sqlite_format_evidence, upgrade_sqlite};
use layerfs_persistence::{
    Lifetime, LifetimeError, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::StoragePolicy;
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use support::Temp;

const CURSOR: [u8; 32] = [73; 32];

fn binding() -> Vec<u8> {
    b"lock-lifetime-tests".to_vec()
}

fn config(path: &Path) -> PersistenceConfig {
    PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

fn authority() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: binding(),
        cursor_key: CURSOR,
        incarnation: 1,
    }
}

fn create(path: &Path) -> SqliteHandles {
    SqliteHandles::create(config(path), StoragePolicy::frozen_default(), &authority()).unwrap()
}

fn create_sealed(path: &Path) {
    drop(create(path).seal().unwrap());
}

fn open_w(path: &Path) -> SqliteHandles {
    SqliteHandles::open_writable(config(path), &binding(), CURSOR).unwrap()
}

fn open_r(path: &Path) -> SqliteHandles {
    SqliteHandles::open_read_only(config(path), &binding(), CURSOR).unwrap()
}

fn stack_bytes(n: u8) -> Vec<u8> {
    let mut b = vec![0x31u8; 17];
    for (i, slot) in b[1..].iter_mut().enumerate() {
        *slot = n.wrapping_mul(29).wrapping_add(i as u8 + 1);
    }
    b
}

fn wait_store_shared(db: &Path) -> Arc<Lifetime> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match Lifetime::store_shared(db) {
            Ok(x) => return x,
            Err(LifetimeError::Busy) if Instant::now() < deadline => {
                std::thread::park_timeout(Duration::from_millis(5));
            }
            Err(e) => panic!("Store S expected, got {e:?}"),
        }
    }
}

fn wait_store_exclusive(db: &Path) -> Arc<Lifetime> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match Lifetime::store_exclusive(db) {
            Ok(x) => return x,
            Err(LifetimeError::Busy) if Instant::now() < deadline => {
                std::thread::park_timeout(Duration::from_millis(5));
            }
            Err(e) => panic!("Store X expected after release, got {e:?}"),
        }
    }
}

fn exact_child_name(name: &str) -> bool {
    [
        ("store.sqlite.project-", "31"),
        ("store.sqlite.branch-", "11"),
    ]
    .into_iter()
    .any(|(prefix, tag)| {
        name.strip_prefix(prefix)
            .and_then(|r| r.strip_suffix(".lock"))
            .is_some_and(|body| {
                body.len() == 34
                    && body.starts_with(tag)
                    && body.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
    })
}

fn child_side_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter(|e| e.file_name().to_str().is_some_and(exact_child_name))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

fn branch_bytes(n: u8) -> Vec<u8> {
    let mut b = stack_bytes(n);
    b[0] = 0x11;
    b
}

fn store_lock_sidecar(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push(".lock");
    PathBuf::from(s)
}

fn scoped_lock_path(db: &Path, label: &str, id: &[u8]) -> PathBuf {
    PathBuf::from(format!(
        "{}.{label}-{}.lock",
        db.display(),
        layerfs_content::object::hex::hex(id)
    ))
}

fn lock_sidecar(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push(".lock");
    PathBuf::from(s)
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_self(mode: &str, db: &Path, branch: &[u8]) -> (ChildGuard, mpsc::Receiver<String>) {
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "lifetime_locks::subprocess_roles_host",
            "--nocapture",
        ])
        .env("LAYERFS_TEST_LIFE_CHILD", mode)
        .env("LAYERFS_TEST_LIFE_DB", db)
        .env(
            "LAYERFS_TEST_LIFE_BRANCH",
            layerfs_content::object::hex::hex(branch),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (line_tx, line_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line_tx.send(line.trim_end().to_owned()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    (ChildGuard(child), line_rx)
}

fn wait_child_ok(child: &mut Child) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return status.success();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::park_timeout(Duration::from_millis(10));
    }
}

fn recv_line(rx: &mpsc::Receiver<String>, what: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(left.as_millis() > 0, "child never reported {what}");
        match rx.recv_timeout(left) {
            Ok(line) if line == what => return line,
            Ok(_) => continue,
            Err(e) => panic!("child never reported {what}: {e}"),
        }
    }
}

#[test]
fn subprocess_roles_host() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    let Ok(mode) = std::env::var("LAYERFS_TEST_LIFE_CHILD") else {
        return;
    };
    let db = PathBuf::from(std::env::var_os("LAYERFS_TEST_LIFE_DB").unwrap());
    let branch_hex = std::env::var("LAYERFS_TEST_LIFE_BRANCH").unwrap_or_default();
    let mut branch = Vec::new();
    for pair in branch_hex.as_bytes().chunks_exact(2) {
        branch.push(u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap());
    }
    match mode.as_str() {
        "store_s" => {
            let handles = open_w(&db);
            println!("STORE_OPEN");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            drop(handles);
        }
        "branch_s" => {
            let s = wait_store_shared(&db);
            let _b = s.branch(&branch, true).unwrap();
            println!("BRANCH_LOCKED");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            drop(s);
        }
        "exec_holder" => {
            let _x = wait_store_exclusive(&db);
            println!("X_LOCKED");
            let _ = std::io::stdout().flush();
            // Hold X across parent's probe until parent answers on stdin, so
            // the probe deterministically runs before execve closes _x.
            let mut ack = String::new();
            let _ = std::io::stdin().read_line(&mut ack);
            use std::os::unix::process::CommandExt;
            let err = Command::new("/bin/sh")
                .args(["-c", "echo EXECED; cat"])
                .exec();
            panic!("exec failed: {err}");
        }
        other => panic!("unknown child mode {other}"),
    }
}

#[test]
fn independent_s_holders_dup_close_and_x_exclusion() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-s-x");
    let db = temp.join("store.sqlite");
    create_sealed(&db);
    let s1 = wait_store_shared(&db);
    let s2 = wait_store_shared(&db);
    let s1_clone = s1.clone();
    assert!(Lifetime::store_exclusive(&db).is_err());
    drop(s1);
    assert!(matches!(
        Lifetime::store_exclusive(&db),
        Err(LifetimeError::Busy)
    ));
    drop(s1_clone);
    assert!(matches!(
        Lifetime::store_exclusive(&db),
        Err(LifetimeError::Busy)
    ));
    drop(s2);
    let x = wait_store_exclusive(&db);
    assert!(matches!(
        Lifetime::store_shared(&db),
        Err(LifetimeError::Busy)
    ));
    assert!(matches!(
        Lifetime::store_exclusive(&db),
        Err(LifetimeError::Busy)
    ));
    drop(x);
    let shared = wait_store_shared(&db);
    // Fork inheritance keeps a reference to the guard's same OFD in the child.
    // Dropping `shared` in the parent closes only the parent's descriptor: an
    // unlock syscall would release the shared OFD, close-only drop must not.
    use std::os::unix::io::AsRawFd;
    let (parent_end, child_end) = std::os::unix::net::UnixStream::pair().unwrap();
    // SAFETY: fork child below touches only `child_end` and calls libc read/_exit,
    // never allocating or touching mutexes, and exits via `_exit(0)`.
    let pid = unsafe { nix::libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        drop(parent_end);
        let mut byte = [0u8; 1];
        unsafe {
            while nix::libc::read(child_end.as_raw_fd(), byte.as_mut_ptr().cast(), 1) > 0 {}
            nix::libc::_exit(0);
        }
    }
    drop(child_end);
    drop(shared);
    assert!(matches!(
        Lifetime::store_exclusive(&db),
        Err(LifetimeError::Busy)
    ));
    drop(parent_end);
    let mut status = 0;
    // SAFETY: `pid` is this fork's direct child; `status` is valid stack memory.
    assert_eq!(unsafe { nix::libc::waitpid(pid, &mut status, 0) }, pid);
    drop(wait_store_exclusive(&db));
    let side = lock_sidecar(&db);
    assert!(side.is_file(), "guard drop never unlinks the side file");
    assert_eq!(
        fs::metadata(&side).unwrap().len(),
        0,
        "zero-payload side file"
    );

    let s = wait_store_shared(&db);
    assert!(matches!(
        s.project(&[0x32; 17], true),
        Err(LifetimeError::Conflict(_))
    ));
    assert!(matches!(
        s.project(&[0x31; 16], true),
        Err(LifetimeError::Conflict(_))
    ));
    assert!(matches!(
        s.branch(&stack_bytes(9), true),
        Err(LifetimeError::Conflict(_))
    ));
    drop(s);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
}

#[test]
fn session_store_s_lasts_until_last_physical_close() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-session");
    let db = temp.join("store.sqlite");
    create_sealed(&db);

    let w = open_w(&db);
    w.close(); // closes admission only, NOT the physical Session.
    assert!(matches!(
        Lifetime::store_exclusive(&db),
        Err(LifetimeError::Busy)
    ));
    let r = open_r(&db);
    let d = SqliteHandles::open_diagnostic(&db, &binding(), CURSOR).unwrap();
    let storage_keep = w.storage.clone();
    drop(w);
    assert!(
        Lifetime::store_exclusive(&db).is_err(),
        "StorageProvider Arc holds Session"
    );
    drop(storage_keep);
    assert!(
        Lifetime::store_exclusive(&db).is_err(),
        "read-only Session still holds S"
    );
    drop(r);
    assert!(
        Lifetime::store_exclusive(&db).is_err(),
        "diagnostic Session still holds S"
    );
    drop(d);
    drop(wait_store_exclusive(&db));

    let (reader, history, deferred) =
        layerfs_persistence::DeferredSqliteWriter::open(config(&db), &binding(), CURSOR).unwrap();
    let writer_storage = deferred.start().unwrap().storage.clone();
    drop(history);
    drop(reader);
    assert!(
        Lifetime::store_exclusive(&db).is_err(),
        "deferred writer holds S"
    );
    drop(writer_storage);
    assert!(Lifetime::store_exclusive(&db).is_err());
    drop(deferred);
    drop(wait_store_exclusive(&db));
}

#[test]
fn cloexec_releases_store_lock_at_exec_while_child_stays_alive() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-exec");
    let db = temp.join("store.sqlite");
    create_sealed(&db);
    let (mut child, rx) = spawn_self("exec_holder", &db, &[]);
    assert_eq!(recv_line(&rx, "X_LOCKED"), "X_LOCKED");
    assert!(matches!(
        Lifetime::store_exclusive(&db),
        Err(LifetimeError::Busy)
    ));
    child
        .0
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"exec-now\n")
        .unwrap();
    assert_eq!(recv_line(&rx, "EXECED"), "EXECED");
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "child still alive after exec"
    );
    drop(wait_store_exclusive(&db));
    drop(child.0.stdin.take());
    assert!(wait_child_ok(&mut child.0), "child did not exit cleanly");
}

#[test]
fn subprocess_kill_frees_store_and_scope_locks_while_sibling_stays() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-kill");
    let db = temp.join("store.sqlite");
    create_sealed(&db);

    let (mut child, rx) = spawn_self("store_s", &db, &[]);
    assert_eq!(recv_line(&rx, "STORE_OPEN"), "STORE_OPEN");
    assert!(matches!(
        Lifetime::store_exclusive(&db),
        Err(LifetimeError::Busy)
    ));
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    drop(wait_store_exclusive(&db));
    drop(open_w(&db));

    let store_s = wait_store_shared(&db);
    let b1 = branch_bytes(1);
    let b2 = branch_bytes(2);
    let (mut c2, rx2) = spawn_self("branch_s", &db, &b1);
    assert_eq!(recv_line(&rx2, "BRANCH_LOCKED"), "BRANCH_LOCKED");
    let live_sibling = store_s.branch(&b2, true).unwrap();
    assert!(matches!(
        store_s.branch(&b1, false),
        Err(LifetimeError::Busy)
    ));
    c2.0.kill().unwrap();
    assert!(!c2.0.wait().unwrap().success());
    drop(store_s.branch(&b1, false).unwrap());
    assert!(matches!(
        store_s.branch(&b2, false),
        Err(LifetimeError::Busy)
    ));
    drop(live_sibling);
    drop(store_s.branch(&b2, false).unwrap());
}

#[test]
fn cross_pid_namespace_kill_frees_scope_locks() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-ns");
    let db = temp.join("store.sqlite");
    create_sealed(&db);
    let b1 = branch_bytes(11);
    let b2 = branch_bytes(12);

    let probe = Command::new("unshare")
        .args(["-Ur", "-p", "-f", "--kill-child", "--mount-proc", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !matches!(probe, Ok(s) if s.success()) {
        let (mut c, rx) = spawn_self("branch_s", &db, &b1);
        assert_eq!(recv_line(&rx, "BRANCH_LOCKED"), "BRANCH_LOCKED");
        c.0.kill().unwrap();
        c.0.wait().unwrap();
        let s = wait_store_shared(&db);
        drop(s.branch(&b1, false).unwrap());
        return;
    }
    let parent_s = wait_store_shared(&db);
    let sibling = parent_s.branch(&b2, true).unwrap();
    let outer = Command::new("unshare")
        .args(["-Ur", "-p", "-f", "--kill-child", "--mount-proc"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "lifetime_locks::subprocess_roles_host",
            "--nocapture",
        ])
        .env("LAYERFS_TEST_LIFE_CHILD", "branch_s")
        .env("LAYERFS_TEST_LIFE_DB", &db)
        .env(
            "LAYERFS_TEST_LIFE_BRANCH",
            layerfs_content::object::hex::hex(&b1),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut guard = ChildGuard(outer);
    let stdout = guard.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if line.trim_end() == "BRANCH_LOCKED" => {
                    let _ = tx.send("BRANCH_LOCKED".to_owned());
                    break;
                }
                Ok(_) => {}
            }
        }
    });
    assert_eq!(recv_line(&rx, "BRANCH_LOCKED"), "BRANCH_LOCKED");
    assert!(matches!(
        parent_s.branch(&b1, false),
        Err(LifetimeError::Busy)
    ));
    guard.0.kill().unwrap();
    assert!(!guard.0.wait().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut freed = false;
    while Instant::now() < deadline {
        if let Ok(x) = parent_s.branch(&b1, false) {
            drop(x);
            freed = true;
            break;
        }
        std::thread::yield_now();
    }
    assert!(freed, "namespace holder death freed its Branch flock");
    assert!(matches!(
        parent_s.branch(&b2, false),
        Err(LifetimeError::Busy)
    ));
    drop(sibling);
    drop(parent_s.branch(&b2, false).unwrap());
}

#[test]
fn split_inode_symlink_and_multi_link_refuse_before_sql() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-inode");
    let db = temp.join("store.sqlite");
    create_sealed(&db);
    let side = lock_sidecar(&db);

    let lock = wait_store_shared(&db);
    lock.check_current().unwrap();
    fs::remove_file(&side).unwrap();
    assert!(matches!(
        lock.check_current(),
        Err(LifetimeError::Conflict(_))
    ));
    drop(lock);

    let lock2 = wait_store_shared(&db);
    let tmp_new = temp.join("new.lock.tmp");
    fs::write(&tmp_new, b"").unwrap();
    fs::rename(&tmp_new, &side).unwrap();
    assert!(matches!(
        lock2.check_current(),
        Err(LifetimeError::Conflict(_))
    ));
    fs::remove_file(&side).unwrap();
    drop(lock2);
    assert!(wait_store_shared(&db).check_current().is_ok());

    let db2 = temp.join("store2.sqlite");
    create_sealed(&db2);
    let side2 = lock_sidecar(&db2);
    fs::remove_file(&side2).unwrap();
    std::os::unix::fs::symlink(&side, &side2).unwrap();
    assert!(SqliteHandles::open_writable(config(&db2), &binding(), CURSOR).is_err());
    assert!(!PathBuf::from(format!("{}-wal", db2.display())).exists());
    fs::remove_file(&side2).unwrap();

    let before_ev = sqlite_format_evidence(&db).unwrap();
    let hard = temp.join("store-hard.sqlite");
    fs::hard_link(&db, &hard).unwrap();
    assert_eq!(fs::metadata(&db).unwrap().nlink(), 2);
    let hard_side = lock_sidecar(&hard);
    match SqliteHandles::open_writable(config(&hard), &binding(), CURSOR) {
        Err(err) => assert!(
            matches!(&err, layerfs_storage::port::PersistenceError::Refused { status } if status.starts_with("Unsupported:")),
            "multi-link refused with Unsupported: {err:?}"
        ),
        Ok(_) => panic!("multi-link DB must refuse open_writable"),
    }
    assert!(!hard_side.exists(), "refused before creating lock sidecar");
    assert!(!PathBuf::from(format!("{}-wal", hard.display())).exists());
    assert!(SqliteHandles::open_read_only(config(&db), &binding(), CURSOR).is_err());
    let raw_ev = sqlite_format_evidence(&db).unwrap();
    assert_eq!(raw_ev.variant, None, "variant is null on multi-link Store");
    assert_eq!(
        raw_ev.raw, before_ev.raw,
        "header user_version still readable"
    );
    assert_eq!(raw_ev.format, before_ev.format);
    let up = upgrade_sqlite(
        &db,
        &layerfs_persistence::upgrade::UpgradeRequest {
            cancel: &std::sync::atomic::AtomicBool::new(false),
            failpoint: None,
        },
        &mut |_| {},
    );
    assert!(matches!(
        up,
        Err(layerfs_persistence::upgrade::UpgradeError::Unsupported(_))
    ));
    fs::remove_file(&hard).unwrap();
    assert_eq!(fs::metadata(&db).unwrap().nlink(), 1);
    drop(open_w(&db));
}

#[test]
fn direct_create_open_snapshot_alias_and_unwritable_sidecar_rules() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-direct");
    let dir = temp.path().join("real-dir");
    fs::create_dir(&dir).unwrap();
    let db = dir.join("store.sqlite");
    let handles = create(&db);
    assert_eq!(
        fs::metadata(lock_sidecar(&db))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let snap_path = temp.path().join("snap.sqlite");
    let sealed = handles.snapshot(&snap_path).unwrap();
    assert!(sealed.path.is_file());
    drop(handles);
    assert!(layerfs_persistence::diagnostic::sqlite_copy_identity(&db, &binding()).unwrap());
    assert!(layerfs_persistence::diagnostic::sqlite_copy_identity(&snap_path, &binding()).unwrap());
    layerfs_persistence::diagnostic::sqlite_structure(
        &db,
        layerfs_persistence::diagnostic::Options::default(),
        &mut |_| {},
    )
    .unwrap();
    drop(open_w(&db));

    let alias_dir = temp.path().join("alias-dir");
    std::os::unix::fs::symlink(&dir, &alias_dir).unwrap();
    let a = open_w(&alias_dir.join("store.sqlite"));
    let b = open_w(&db);
    assert!(
        Lifetime::store_exclusive(&db).is_err(),
        "alias open shares Store S namespace"
    );
    let lock_count = fs::read_dir(&dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".lock")
        })
        .count();
    assert_eq!(lock_count, 1, "one lock side file for aliases");
    drop(b);
    drop(a);
    drop(wait_store_exclusive(&db));

    let ro_existing = temp.path().join("ro-existing");
    let ro_missing = temp.path().join("ro-missing");
    fs::create_dir(&ro_existing).unwrap();
    fs::create_dir(&ro_missing).unwrap();
    let exist_db = ro_existing.join("store.sqlite");
    create_sealed(&exist_db);
    fs::copy(&exist_db, ro_missing.join("store.sqlite")).unwrap();
    assert!(lock_sidecar(&exist_db).exists());
    assert!(!lock_sidecar(&ro_missing.join("store.sqlite")).exists());
    fs::set_permissions(&ro_existing, PermissionsExt::from_mode(0o555)).unwrap();
    fs::set_permissions(&ro_missing, PermissionsExt::from_mode(0o555)).unwrap();
    drop(Lifetime::store_shared(&exist_db).unwrap());
    match Lifetime::store_shared(&ro_missing.join("store.sqlite")) {
        Err(LifetimeError::Busy) => {
            panic!("missing .lock refusal must come from open, never lock contention")
        }
        Err(_) => {}
        Ok(_) => panic!("missing .lock in non-writable dir must not open"),
    }
    assert!(
        SqliteHandles::open_read_only(config(&ro_missing.join("store.sqlite")), &binding(), CURSOR)
            .is_err(),
        "open_read_only refuses before SQLite when .lock cannot be opened"
    );
    assert!(!lock_sidecar(&ro_missing.join("store.sqlite")).exists());
    assert!(!PathBuf::from(format!("{}-wal", ro_missing.join("store.sqlite").display())).exists());
    assert!(!PathBuf::from(format!("{}-shm", ro_missing.join("store.sqlite").display())).exists());
    fs::set_permissions(&ro_existing, PermissionsExt::from_mode(0o755)).unwrap();
    fs::set_permissions(&ro_missing, PermissionsExt::from_mode(0o755)).unwrap();
}

#[test]
fn read_only_mount_existing_sidecar_opens_and_missing_refuses() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    if let Ok(mnt) = std::env::var("LAYERFS_TEST_RO_INNER") {
        let mnt = PathBuf::from(mnt);
        let existing = mnt.join("existing.sqlite");
        assert!(lock_sidecar(&existing).exists());
        drop(Lifetime::store_shared(&existing).unwrap());
        let missing = mnt.join("missing.sqlite");
        match SqliteHandles::open_read_only(config(&missing), &binding(), CURSOR) {
            Err(layerfs_storage::port::PersistenceError::Refused { status }) => {
                assert!(
                    status.starts_with("Unsupported:"),
                    "clean Unsupported: {status}"
                );
            }
            _other => {
                panic!("missing .lock on read-only mount must refuse Unsupported, err variant received")
            }
        }
        assert!(matches!(
            Lifetime::store_shared(&missing),
            Err(LifetimeError::Unsupported(_))
        ));
        assert!(!PathBuf::from(format!("{}-wal", missing.display())).exists());
        return;
    }
    let probe = Command::new("unshare")
        .args(["-Urm", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !matches!(probe, Ok(s) if s.success()) {
        eprintln!(
            "read-only mount userns unavailable here; non-writable directory case covers refusal"
        );
        return;
    }
    let root_dir = PathBuf::from(format!("/var/tmp/lfs-ro-mnt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root_dir);
    fs::create_dir_all(root_dir.join("mnt")).unwrap();
    let mnt = root_dir.join("mnt");
    create_sealed(&mnt.join("existing.sqlite"));
    create_sealed(&mnt.join("missing.sqlite"));
    fs::remove_file(lock_sidecar(&mnt.join("missing.sqlite"))).unwrap();
    let shell = format!(
        "mount --bind '{mnt}' '{mnt}' && mount -o remount,bind,ro '{mnt}' && exec env LAYERFS_TEST_RO_INNER='{mnt}' '{exe}' --exact lifetime_locks::read_only_mount_existing_sidecar_opens_and_missing_refuses --nocapture",
        mnt = mnt.display(),
        exe = std::env::current_exe().unwrap().display()
    );
    let status = Command::new("unshare")
        .args(["-Urm", "sh", "-c", &shell])
        .status()
        .unwrap();
    assert!(
        status.success(),
        "read-only mount sidecar test failed: {status}"
    );
    fs::remove_dir_all(&root_dir).unwrap();
}

#[test]
fn scoped_locks_hierarchy_and_1024_child_reclaim_under_store_x() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-scope-bounds");
    let db = temp.join("store.sqlite");
    create_sealed(&db);
    let s = wait_store_shared(&db);

    let b1_s1 = s.branch(&branch_bytes(21), true).unwrap();
    let b1_s2 = s.branch(&branch_bytes(21), true).unwrap();
    let b2_s = s.branch(&branch_bytes(22), true).unwrap();
    assert!(matches!(
        s.branch(&branch_bytes(21), false),
        Err(LifetimeError::Busy)
    ));
    drop(b1_s1);
    assert!(matches!(
        s.branch(&branch_bytes(21), false),
        Err(LifetimeError::Busy)
    ));
    drop(b1_s2);
    drop(s.branch(&branch_bytes(21), false).unwrap());
    assert!(matches!(
        s.branch(&branch_bytes(22), false),
        Err(LifetimeError::Busy)
    ));
    drop(b2_s);
    drop(s.branch(&branch_bytes(22), false).unwrap());

    let stack1 = stack_bytes(31);
    let stack2 = stack_bytes(32);
    let proj_x = s.project(&stack1, false).unwrap();
    assert!(matches!(s.project(&stack1, true), Err(LifetimeError::Busy)));
    let other_p_s = s.project(&stack2, true).unwrap();
    assert!(other_p_s.check_current().is_ok());
    drop(proj_x);
    let p1_s = s.project(&stack1, true).unwrap();
    assert!(matches!(
        s.project(&stack1, false),
        Err(LifetimeError::Busy)
    ));
    drop(p1_s);
    drop(other_p_s);
    drop(s);

    for i in 0..1024u16 {
        let mut p = vec![0x31u8; 17];
        p[1..3].copy_from_slice(&i.to_be_bytes());
        p[3] = 0x5a;
        let ps = wait_store_shared(&db);
        drop(ps.project(&p, true).unwrap());
        let mut b = p.clone();
        b[0] = 0x11;
        drop(ps.branch(&b, true).unwrap());
        drop(ps);
    }
    let dir = temp.path();
    let malformed: &[&str] = &[
        "store.sqlite.project-31.lock",
        "store.sqlite.project-321100000000000000000000000000000000.lock",
        "store.sqlite.branch-3111000000000000000000000000000000.lock",
        "store.sqlite.project-31110000000000000000000000000000000G.lock",
        "store.sqlite.project-3111000000000000000000000000000000.lock.bak",
        "store.sqlite.unrelated.lock",
        "ordinary.file",
    ];
    for name in malformed {
        fs::write(dir.join(name), b"keep").unwrap();
    }
    let target_sentinel = dir.join("symlink-target-keep");
    fs::write(&target_sentinel, b"target bytes").unwrap();
    let sym_name = dir.join("store.sqlite.project-31ffffffffffffffffffffffffffffffff.lock");
    std::os::unix::fs::symlink(&target_sentinel, &sym_name).unwrap();

    let covering_x = wait_store_exclusive(&db);
    let expected_before = child_side_files(temp.path());
    assert!(expected_before.len() >= 2048);
    let reclaimed = Lifetime::reclaim_scoped(&db).unwrap();
    assert_eq!(
        reclaimed as usize,
        expected_before.len(),
        "every child lock side file on disk reclaimed under Store X"
    );
    assert!(
        child_side_files(temp.path()).is_empty(),
        "no child side files left"
    );
    drop(covering_x);

    for name in malformed {
        assert_eq!(
            fs::read(dir.join(name)).unwrap(),
            b"keep",
            "unrelated/malformed survives: {name}"
        );
    }
    assert!(fs::symlink_metadata(&sym_name)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&target_sentinel).unwrap(), b"target bytes");
    assert!(
        lock_sidecar(&db).is_file(),
        "Store <db>.lock itself not reclaimed"
    );

    let s = wait_store_shared(&db);
    let mut fresh_p = vec![0x31u8; 17];
    fresh_p[3] = 0x5a;
    let pl = s.project(&fresh_p, true).unwrap();
    assert!(pl.check_current().is_ok());
}

fn seed_value() -> u64 {
    match std::env::var("LAYERFS_TEST_SEED") {
        Ok(text) => {
            let t = text.trim();
            if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).unwrap()
            } else {
                t.parse::<u64>().unwrap()
            }
        }
        Err(_) => 0x0000_0471_2026_1230,
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn lock_holders_diag(lock_path: &Path) -> String {
    let ino = fs::metadata(lock_path).map(|m| m.ino()).unwrap_or(0);
    let ino_text = ino.to_string();
    let mut proc_locks = Vec::new();
    if let Ok(content) = fs::read_to_string("/proc/locks") {
        for line in content.lines() {
            if ino != 0
                && line
                    .split_whitespace()
                    .any(|tok| tok.split(':').next_back() == Some(ino_text.as_str()))
            {
                proc_locks.push(line.to_owned());
            }
        }
    }
    let mut holders = Vec::new();
    if let Ok(pids) = fs::read_dir("/proc") {
        for p in pids.flatten() {
            let name = p.file_name().to_string_lossy().to_string();
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(fds) = fs::read_dir(p.path().join("fd")) {
                let n = fds
                    .flatten()
                    .filter(|fd| fs::read_link(fd.path()).ok().as_deref() == Some(lock_path))
                    .count();
                if n > 0 {
                    let cmd = fs::read(p.path().join("cmdline")).unwrap_or_default();
                    holders.push(format!(
                        "pid={name} fds={n} cmd={}",
                        String::from_utf8_lossy(&cmd).replace('\0', " ")
                    ));
                }
            }
        }
    }
    format!("holders={holders:?} proc_locks={proc_locks:?}")
}

fn model_acquire<T>(
    f: impl Fn() -> Result<T, LifetimeError>,
    expected_ok: bool,
    lock_path: &Path,
) -> Option<T> {
    match f() {
        Ok(lt) => Some(lt),
        Err(LifetimeError::Busy) if !expected_ok => None,
        Err(LifetimeError::Busy) => panic!(
            "model expected single nonblocking grant on {} but got Busy; {}",
            lock_path.display(),
            lock_holders_diag(lock_path)
        ),
        Err(e) => panic!("unexpected lock error expected_ok={expected_ok}: {e:?}"),
    }
}

#[test]
fn seeded_lock_table_model_matches_pure_rust_oracle() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    enum Res {
        Store,
        Project(u8),
        Branch(u8),
    }
    struct ModelGroup {
        refs: usize,
        resources: Vec<(Res, bool)>,
    }
    struct Slot {
        gid: usize,
        arc: Arc<Lifetime>,
        keep_base_slot: Option<usize>,
    }

    // Independent pure-Rust lock-table oracle: per resource, a list of
    // `(group_id, exclusive)` held OFDs. Same `group_id` shares one OFD (`Arc` clone).
    // Child lock slots depend on a live Store S slot so covering Store X never
    // reclaims a lock file a live model group still holds (the §3 rule).
    let seed = seed_value();
    println!("LOCK_MODEL seed={seed} trials=32");
    let mut rng = SplitMix64(seed);
    let temp = Temp::new("life-model");
    let db = temp.join("store.sqlite");
    create_sealed(&db);

    for trial in 0..32u32 {
        let mut model_files: HashMap<Res, Vec<(usize, bool)>> = HashMap::new();
        let mut groups: HashMap<usize, ModelGroup> = HashMap::new();
        let mut slots: Vec<Option<Slot>> = Vec::new();
        let mut next_group = 1usize;

        let conflicts =
            |files: &HashMap<Res, Vec<(usize, bool)>>, group: usize, res: Res, ex: bool| {
                files.get(&res).is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|(g, held_ex)| *g != group && (*held_ex || ex))
                })
            };

        let add_group = |model_files: &mut HashMap<Res, Vec<(usize, bool)>>,
                         groups: &mut HashMap<usize, ModelGroup>,
                         gid: usize,
                         resources: &[(Res, bool)]| {
            for (r, ex) in resources {
                model_files.entry(*r).or_default().push((gid, *ex));
            }
            groups.insert(
                gid,
                ModelGroup {
                    refs: 1,
                    resources: resources.to_vec(),
                },
            );
        };

        for _step in 0..80 {
            let action = rng.next() % 12;
            if action < 5 {
                let kind = (rng.next() % 4) as u8;
                let p_idx = (rng.next() % 3) as u8 + 1;
                let b_idx = (rng.next() % 3) as u8 + 10;
                if kind < 2 {
                    let ex = kind == 1;
                    let gid = next_group;
                    next_group += 1;
                    let expected_ok = !conflicts(&model_files, gid, Res::Store, ex);
                    let made = model_acquire(
                        || {
                            if ex {
                                Lifetime::store_exclusive(&db)
                            } else {
                                Lifetime::store_shared(&db)
                            }
                        },
                        expected_ok,
                        &store_lock_sidecar(&db),
                    );
                    if expected_ok {
                        let arc = made.unwrap_or_else(|| {
                            panic!("trial {trial}: Store lock expected grant ex={ex}")
                        });
                        add_group(&mut model_files, &mut groups, gid, &[(Res::Store, ex)]);
                        slots.push(Some(Slot {
                            gid,
                            arc,
                            keep_base_slot: None,
                        }));
                    } else {
                        assert!(
                            made.is_none(),
                            "trial {trial}: Store lock expected Busy ex={ex}"
                        );
                        slots.push(None);
                    }
                } else {
                    // Find or create a Store S slot that stays alive while child slot lives.
                    let existing_s = slots.iter().position(|s| {
                        s.as_ref().is_some_and(|slot| {
                            groups.get(&slot.gid).is_some_and(|g| {
                                g.resources.iter().any(|(r, ex)| *r == Res::Store && !*ex)
                            })
                        })
                    });
                    let (base_slot, base_arc): (Option<usize>, Option<Arc<Lifetime>>) =
                        match existing_s {
                            Some(idx) => {
                                (Some(idx), Some(slots[idx].as_ref().unwrap().arc.clone()))
                            }
                            None => {
                                let s_blocked =
                                    conflicts(&model_files, usize::MAX, Res::Store, false);
                                let got = model_acquire(
                                    || Lifetime::store_shared(&db),
                                    !s_blocked,
                                    &store_lock_sidecar(&db),
                                );
                                match got {
                                    Some(a) if !s_blocked => {
                                        let base_gid = next_group;
                                        next_group += 1;
                                        let arc_s = a;
                                        add_group(
                                            &mut model_files,
                                            &mut groups,
                                            base_gid,
                                            &[(Res::Store, false)],
                                        );
                                        slots.push(Some(Slot {
                                            gid: base_gid,
                                            arc: arc_s.clone(),
                                            keep_base_slot: None,
                                        }));
                                        (Some(slots.len() - 1), Some(arc_s))
                                    }
                                    None if s_blocked => (None, None),
                                    _ => panic!("base Store S model expectation violated"),
                                }
                            }
                        };
                    let p_bytes = stack_bytes(p_idx);
                    let b_bytes = branch_bytes(b_idx);
                    let (res, ex) = if kind == 2 {
                        let sh = rng.next() % 2 == 0;
                        (Res::Project(p_idx), !sh)
                    } else {
                        let sh = rng.next() % 2 == 0;
                        (Res::Branch(b_idx), !sh)
                    };
                    let child_gid = next_group;
                    next_group += 1;
                    // Fresh child acquisition never self-conflicts with base S (base S is Store S, child is Project/Branch lock).
                    let expected_ok =
                        base_slot.is_some() && !conflicts(&model_files, child_gid, res, ex);
                    let child_side = if kind == 2 {
                        scoped_lock_path(&db, "project", &p_bytes)
                    } else {
                        scoped_lock_path(&db, "branch", &b_bytes)
                    };
                    let made = match &base_arc {
                        Some(bs) => model_acquire(
                            || {
                                if kind == 2 {
                                    bs.project(&p_bytes, !ex)
                                } else {
                                    bs.branch(&b_bytes, !ex)
                                }
                            },
                            expected_ok,
                            &child_side,
                        )
                        .map(Arc::new),
                        None => None,
                    };
                    if expected_ok {
                        let arc = made.unwrap_or_else(|| {
                            panic!("trial {trial}: child lock expected grant {res:?} ex={ex}")
                        });
                        add_group(&mut model_files, &mut groups, child_gid, &[(res, ex)]);
                        slots.push(Some(Slot {
                            gid: child_gid,
                            arc,
                            keep_base_slot: base_slot,
                        }));
                    } else {
                        assert!(
                            made.is_none(),
                            "trial {trial}: child lock expected refusal {res:?} ex={ex}"
                        );
                        slots.push(None);
                    }
                }
            } else if action < 8 {
                // Drop a slot that no other live slot depends on for Store S.
                let depended: BTreeSet<usize> = slots
                    .iter()
                    .flatten()
                    .filter_map(|s| s.keep_base_slot)
                    .collect();
                let live: Vec<usize> = slots
                    .iter()
                    .enumerate()
                    .filter(|(i, s)| s.is_some() && !depended.contains(i))
                    .map(|(i, _)| i)
                    .collect();
                if !live.is_empty() {
                    let pick = live[(rng.next() as usize) % live.len()];
                    let slot = slots[pick].take().unwrap();
                    let gid = slot.gid;
                    let model_refs = groups.get(&gid).map(|g| g.refs).unwrap_or(0);
                    assert_eq!(
                        model_refs,
                        Arc::strong_count(&slot.arc),
                        "model refs equal Arc strong_count"
                    );
                    let group = groups.get_mut(&gid).unwrap();
                    group.refs -= 1;
                    let last = group.refs == 0;
                    let released = group.resources.clone();
                    drop(slot);
                    if last {
                        for (r, _) in released {
                            if let Some(entries) = model_files.get_mut(&r) {
                                entries.retain(|(g, _)| *g != gid);
                            }
                        }
                        groups.remove(&gid);
                    }
                }
            } else if action == 8 {
                // Clone an existing Arc into a new slot (same OFD group).
                let live: Vec<usize> = slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_some())
                    .map(|(i, _)| i)
                    .collect();
                if !live.is_empty() {
                    let pick = live[(rng.next() as usize) % live.len()];
                    let s = slots[pick].as_ref().unwrap();
                    let (gid, cloned, base) = (s.gid, s.arc.clone(), s.keep_base_slot);
                    groups.get_mut(&gid).unwrap().refs += 1;
                    slots.push(Some(Slot {
                        gid,
                        arc: cloned,
                        keep_base_slot: base,
                    }));
                }
            } else if action == 9
                && !model_files
                    .get(&Res::Store)
                    .is_some_and(|v| v.iter().any(|(_, ex)| *ex))
            {
                // Wrong tag/width refusals never create files (when no Store X held).
                let bs = model_acquire(
                    || Lifetime::store_shared(&db),
                    true,
                    &store_lock_sidecar(&db),
                )
                .unwrap();
                let before_count = fs::read_dir(temp.path()).unwrap().count();
                assert!(bs.project(&[0x11; 17], true).is_err());
                assert!(bs.branch(&[0x31; 17], true).is_err());
                assert!(bs.project(&[0x31; 18], true).is_err());
                assert_eq!(fs::read_dir(temp.path()).unwrap().count(), before_count);
                drop(bs);
            } else {
                // Covering Store X reclamation only when model holds no Store S/X.
                let store_held = model_files.get(&Res::Store).is_some_and(|v| !v.is_empty());
                if !store_held {
                    let expected_on_disk = child_side_files(temp.path());
                    let x = model_acquire(
                        || Lifetime::store_exclusive(&db),
                        true,
                        &store_lock_sidecar(&db),
                    )
                    .unwrap();
                    assert!(matches!(
                        Lifetime::store_shared(&db),
                        Err(LifetimeError::Busy)
                    ));
                    let n = Lifetime::reclaim_scoped(&db).unwrap();
                    assert_eq!(usize::try_from(n).unwrap(), expected_on_disk.len());
                    for path in expected_on_disk {
                        assert!(
                            !path.exists(),
                            "reclaimed child side file removed under Store X"
                        );
                    }
                    assert!(child_side_files(temp.path()).is_empty());
                    drop(x);
                }
            }
        }
        // Drop every remaining slot in reverse dependency order.
        for slot in slots.iter_mut().rev() {
            let _ = slot.take();
        }
        drop(wait_store_exclusive(&db));
    }
}

#[test]
fn symlinked_db_shares_one_side_lock_across_session_side_and_removal() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-symlink-db");
    let elsewhere = temp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let real = elsewhere.join("real.sqlite");
    create_sealed(&real);
    let dir = temp.path().join("dir");
    fs::create_dir(&dir).unwrap();
    let alias = dir.join("store.sqlite");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    assert!(!lock_sidecar(&alias).exists());

    let session_via_alias = open_w(&alias);
    assert!(matches!(
        Lifetime::removal_exclusive(&alias),
        Err(LifetimeError::Busy)
    ));
    assert!(matches!(
        Lifetime::removal_exclusive(&real),
        Err(LifetimeError::Busy)
    ));
    assert!(!lock_sidecar(&alias).exists());
    drop(session_via_alias);

    let rem_x = Lifetime::removal_exclusive(&alias).unwrap();
    assert!(matches!(
        Lifetime::side_shared(&real),
        Err(LifetimeError::Busy)
    ));
    assert!(matches!(
        Lifetime::side_shared(&alias),
        Err(LifetimeError::Busy)
    ));
    drop(rem_x);

    let x_real = Lifetime::store_exclusive(&real).unwrap();
    assert!(matches!(
        Lifetime::side_shared(&alias),
        Err(LifetimeError::Busy)
    ));
    drop(x_real);

    let session_via_real = open_w(&real);
    assert!(matches!(
        Lifetime::removal_exclusive(&alias),
        Err(LifetimeError::Busy)
    ));
    drop(session_via_real);

    // Dangling symlink falls back to canonical parent + name, never redirects outside `dir`.
    let later = elsewhere.join("later.sqlite");
    let dangling = dir.join("dangling.sqlite");
    std::os::unix::fs::symlink(&later, &dangling).unwrap();
    let dx = Lifetime::removal_exclusive(&dangling).unwrap();
    assert!(lock_sidecar(&dangling).is_file());
    assert!(!lock_sidecar(&later).exists());
    drop(dx);
}

#[test]
fn dangling_symlink_read_heads_creates_no_side_file() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-dangling-heads");
    let target = temp.path().join("absent-target.sqlite");
    let alias = temp.path().join("alias.sqlite");
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    assert!(matches!(
        Lifetime::side_shared(&alias),
        Err(LifetimeError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound
    ));
    assert!(layerfs_persistence::read_heads(&alias).is_err());
    assert!(
        !lock_sidecar(&alias).exists(),
        "no alias .lock sidecar created"
    );
    assert!(
        !lock_sidecar(&target).exists(),
        "no target .lock sidecar created"
    );

    // A hard-linked multi-link regular file still passes metadata and reads heads.
    let real = temp.path().join("real.sqlite");
    create_sealed(&real);
    let linked = temp.path().join("linked.sqlite");
    fs::hard_link(&real, &linked).unwrap();
    assert!(layerfs_persistence::read_heads(&linked).is_ok());
    let canonical_linked = fs::canonicalize(&linked).unwrap();
    assert!(lock_sidecar(&canonical_linked).is_file());
}

#[test]
fn missing_path_probes_leave_no_lock_side_file() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("life-missing-probes");
    let probes: Vec<PathBuf> = (0..4)
        .map(|i| temp.path().join(format!("missing-{i}.sqlite")))
        .collect();
    assert!(layerfs_persistence::read_heads(&probes[0]).is_err());
    assert!(layerfs_persistence::diagnostic::sqlite_structure(
        &probes[1],
        layerfs_persistence::diagnostic::Options::default(),
        &mut |_| {},
    )
    .is_err());
    assert!(layerfs_persistence::diagnostic::sqlite_copy_identity(&probes[2], &binding()).is_err());
    assert!(sqlite_format_evidence(&probes[3]).is_err());
    for p in &probes {
        assert!(
            !lock_sidecar(p).exists(),
            "no .lock created for {}",
            p.display()
        );
    }
    assert!(fs::read_dir(temp.path()).unwrap().all(|e| !e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".lock")));
}
