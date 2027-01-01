//! The host environment holds a Store against `store disconnect` and
//! against a `store connect` that changes its address or login
//! (`inventory::store_idle`, the one check both run under the home and Store
//! locks; owner 2026-12-28, layerfs-project#542) while a host mount is on
//! its way. The connect's own refusal, through that check, is driven against
//! a real server in `layerfs-api`'s `postgres` tests.
//!
//! The host mount's window (layerfs-project#542 gap 1): it writes its daemon
//! entry and takes `machine/<host>/mount.lock` under the home lock, then
//! releases the home lock before it takes `sandbox/.host.lock` to start the
//! daemon. In that window no daemon record and no turn says it runs; the
//! mount lock does, until the mount returns.
use layerfs_home::disk::{paths, write_record};
use layerfs_home::json::parse;
use layerfs_home::names::{HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::lifecycle::host_mount;
use layerfs_sandbox::record::{DaemonEntry, SandboxRecord};
use layerfs_sandbox::status::inventory;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A home with the host machine, machine `dev` (a Lima VM nothing runs) and
/// PostgreSQL Store `pg`; no Sandbox.
fn home() -> Home {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("lfs-in-use-{}-{next}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    layerfs_home::disk::private_dir(&home).unwrap();
    layerfs_home::disk::ensure(&home).unwrap();
    let record = |path: PathBuf, text: &str| write_record(&path, &parse(text).unwrap()).unwrap();
    record(
        paths::machine_record(&home, HOST_MACHINE),
        r#"{"platform":"host"}"#,
    );
    record(
        paths::machine_record(&home, "dev"),
        r#"{"platform":"lima","vm_name":"layerfs-00000000-dev"}"#,
    );
    record(
        paths::store_record(&home, "pg"),
        r#"{"name":"pg","kind":"postgresql","url":"postgresql://db.test/app","user":"alice","schema":"layerfs"}"#,
    );
    Home(home)
}

/// Sandbox `name` on `machine`, recording a daemon of `pg` (`state`).
fn sandbox(home: &Path, name: &str, machine: &str, state: &str) {
    let text = format!(
        r#"{{"v":1,"layout":5,"name":"{name}","id":"{name}","machine":"{machine}","daemons":[{{"store":"pg","state":"{state}"}}]}}"#
    );
    write_record(&paths::sandbox_record(home, name), &parse(&text).unwrap()).unwrap();
}

fn held(refusal: SdkRefusal, said: &str) {
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(refusal.message.contains(said), "{said}: {refusal:?}");
}

/// Gap 1: a host mount that wrote its daemon entry and released the home
/// lock, but has not taken the host folder's turn yet, holds the Store
/// until it returns; its guard's drop (an error or a panic unwinding)
/// lets the next check through.
#[test]
fn a_host_mount_on_its_way_holds_the_store_until_it_returns() {
    let home = home();
    let mount = {
        let _lock = layerfs_home::lock::home::take(&home.0).unwrap();
        let mount = host_mount::begin(&home.0).unwrap();
        sandbox(&home.0, HOST_ENVIRONMENT, HOST_MACHINE, "starting");
        mount
    };
    let refusal = inventory::store_idle(&home.0, "pg").unwrap_err();
    held(refusal, "Store pg has running Sandboxes: host");
    let record = SandboxRecord::read(&home.0, HOST_ENVIRONMENT)
        .unwrap()
        .unwrap();
    assert!(record.daemon_of("pg").is_some(), "the entry is kept");
    // a panic in the mount drops its guard
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _mount = mount;
        panic!("the mount failed");
    }));
    assert!(unwound.is_err());
    inventory::store_idle(&home.0, "pg").unwrap();
}

/// Gap 1, raced: a host mount and a check of its Store run at once, many
/// times over. The check sees the mount's entry (held), or the entry is
/// written after it (the mount then reads the record as the check left
/// it): never a free Store with the mount's entry and no guard.
#[test]
fn a_check_and_a_host_mount_at_once_see_one_another() {
    for _ in 0..50 {
        let home = home();
        let root = home.0.clone();
        let mounting = std::thread::spawn(move || {
            let _lock = layerfs_home::lock::home::take(&root).unwrap();
            let mount = host_mount::begin(&root).unwrap();
            sandbox(&root, HOST_ENVIRONMENT, HOST_MACHINE, "starting");
            mount
        });
        let checked = {
            let _lock = layerfs_home::lock::home::take(&home.0).unwrap();
            let entry = SandboxRecord::read(&home.0, HOST_ENVIRONMENT).unwrap();
            let entry = entry.is_some_and(|record| record.daemon_of("pg").is_some());
            (entry, inventory::store_idle(&home.0, "pg"))
        };
        let mount = mounting.join().unwrap();
        match checked {
            (true, result) => held(result.unwrap_err(), "Sandboxes: host"),
            (false, result) => result.unwrap(),
        }
        held(
            inventory::store_idle(&home.0, "pg").unwrap_err(),
            "Sandboxes: host",
        );
        drop(mount);
        inventory::store_idle(&home.0, "pg").unwrap();
    }
}

/// Two host mounts of the Store at once: the first adds the daemon entry
/// the second finds, then is refused before placement and drops it. The
/// second still holds the host mount lock, so the Store is held, entry or
/// none, until it returns; its daemon is then recorded anew.
#[test]
fn a_refused_host_mount_leaves_the_store_held_by_the_other_one() {
    let home = home();
    let root = &home.0;
    let record = format!(
        r#"{{"v":1,"layout":5,"name":"{HOST_ENVIRONMENT}","id":"{HOST_ENVIRONMENT}","machine":"{HOST_MACHINE}","daemons":[]}}"#
    );
    write_record(
        &paths::sandbox_record(root, HOST_ENVIRONMENT),
        &parse(&record).unwrap(),
    )
    .unwrap();
    let read = || {
        SandboxRecord::read(root, HOST_ENVIRONMENT)
            .unwrap()
            .unwrap()
    };
    let admit = || {
        let _lock = layerfs_home::lock::home::take(root).unwrap();
        let mount = host_mount::begin(root).unwrap();
        let _sandbox = layerfs_sandbox::record::lock(root, HOST_ENVIRONMENT).unwrap();
        let added = read().daemon_of("pg").is_none();
        if added {
            let entry = DaemonEntry::pending("pg");
            read().with_daemon_entry(entry).write(root).unwrap();
        }
        (mount, added)
    };
    let settle = |runs, added| {
        let _lock = layerfs_home::lock::home::take(root).unwrap();
        let _sandbox = layerfs_sandbox::record::lock(root, HOST_ENVIRONMENT).unwrap();
        if let Some(settled) = read().after_mount("pg", 4, (Some(runs), added)) {
            settled.write(root).unwrap();
        }
    };
    let (first, added) = admit();
    let (second, also) = admit();
    assert!(added && !also);
    settle(false, true);
    drop(first);
    assert!(read().daemon_of("pg").is_none(), "the first dropped it");
    held(
        inventory::store_idle(root, "pg").unwrap_err(),
        "Store pg has running Sandboxes: host",
    );
    settle(true, false);
    assert!(read().daemon_of("pg").is_some(), "recorded anew");
    held(
        inventory::store_idle(root, "pg").unwrap_err(),
        "Store pg has running Sandboxes: host",
    );
    drop(second);
    // no daemon record and no start: gone, and forgotten
    inventory::store_idle(root, "pg").unwrap();
    assert!(read().daemon_of("pg").is_none());
}
