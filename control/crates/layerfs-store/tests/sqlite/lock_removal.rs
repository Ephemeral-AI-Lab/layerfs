//! Ordered final Store directory drain, lock-file retry cleanup, Store X
//! step custody, `.users.lock` preservation and same-name recreation.
#![cfg(target_os = "linux")]

use layerfs_home::disk::{layout, paths};
use layerfs_home::names::StoreName;
use layerfs_persistence::{Lifetime, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::backend::sqlite::remove::remove;
use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
use layerfs_store::backend::sqlite::step_run;
use layerfs_store::LEASES;
use std::sync::atomic::{AtomicU64, Ordering};
static NEXT: AtomicU64 = AtomicU64::new(0);
use std::{
    fs,
    path::{Path, PathBuf},
};

fn make_home(tag: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!(
        "layerfs-pr4a-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&home);
    layout::create(&home).unwrap();
    home
}

fn lock_files_in(store_file: &Path) -> Vec<PathBuf> {
    let s = Lifetime::store_shared(store_file).unwrap();
    let mut out = Vec::new();
    for i in 0..8u8 {
        let mut stack = vec![0x31u8; 17];
        stack[1] = i + 1;
        let b = s.project(&stack, true).unwrap();
        out.push(PathBuf::from(format!(
            "{}.project-{}.lock",
            store_file.display(),
            layerfs_content::object::hex::hex(&stack)
        )));
        drop(b);
        let mut br = stack.clone();
        br[0] = 0x11;
        let bg = s.branch(&br, true).unwrap();
        out.push(PathBuf::from(format!(
            "{}.branch-{}.lock",
            store_file.display(),
            layerfs_content::object::hex::hex(&br)
        )));
        drop(bg);
    }
    drop(s);
    let mut sl = store_file.as_os_str().to_owned();
    sl.push(".lock");
    out.push(PathBuf::from(sl));
    out
}

#[test]
fn step_remove_drains_locks_and_interrupted_leftovers_without_enotempty() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = make_home("step-remove");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let file = paths::store_file(&home, "shop");
    let dir = paths::store_dir(&home, "shop");
    let locks = lock_files_in(&file);
    assert!(
        locks.iter().all(|p| p.is_file()),
        "child and Store lock side files exist"
    );
    // `.<store>.users.lock` lives outside the Store directory and is created by the lease gate.
    let users_lock = home.join("store").join(".shop.users.lock");

    // PrepareRemove binds proof in step lock; Remove drains under Store X.
    let record = layerfs_store::admin::record::store::StoreRecord::of(&home, "shop")
        .unwrap()
        .to_record()
        .clone();
    let mut prep = StepFrame::on("shop", StoreStep::PrepareRemove);
    prep.store_record = Some(record.clone());
    let placement = "op-pr4a-step-remove-1";
    step_run::run(&home, &prep.placement(placement)).unwrap();
    let removed = step_run::run(
        &home,
        &StepFrame::on("shop", StoreStep::Remove).placement(placement),
    )
    .unwrap();
    assert!(removed.get_bool("removed"));
    assert!(
        !dir.exists(),
        "Store directory removed cleanly (no ENOTEMPTY)"
    );
    assert!(
        users_lock.is_file(),
        ".<store>.users.lock outside directory preserved"
    );

    // Interrupted-removal leftover: no `store.sqlite`, lock files plus foreign leftover subdirectory.
    fs::create_dir_all(&dir).unwrap();
    let incoming = dir.join("store.sqlite.incoming");
    fs::write(&incoming, b"partial").unwrap();
    for suffix in [
        ".lock",
        ".project-31111111111111111111111111111111.lock",
        ".branch-11111111111111111111111111111111.lock",
    ] {
        fs::write(format!("{}{suffix}", file.display()), b"").unwrap();
    }
    fs::create_dir(dir.join("leftover.dir")).unwrap();
    fs::write(dir.join("leftover.dir").join("part"), b"x").unwrap();
    // Pre-existing staging custody still refuses an unproven `.incoming` delete.
    let unproven = step_run::run(
        &home,
        &StepFrame::on("shop", StoreStep::Remove).placement("op-pr4a-step-remove-partial"),
    )
    .unwrap_err();
    assert_eq!(
        unproven.code, "Conflict",
        "unproven .incoming refused: {unproven:?}"
    );
    assert!(
        incoming.exists(),
        "refused unproven .incoming stays in place"
    );
    assert!(dir.exists());
    fs::remove_file(&incoming).unwrap();
    // Recordless Remove must not drain foreign residue (`leftover.dir`): strict rmdir refuses ENOTEMPTY.
    let refused_leftover = step_run::run(
        &home,
        &StepFrame::on("shop", StoreStep::Remove).placement("op-pr4a-step-remove-foreign-leftover"),
    )
    .expect_err("recordless Remove with foreign leftover.dir must refuse ENOTEMPTY");
    assert_eq!(refused_leftover.code, "Failed", "{refused_leftover:?}");
    assert!(
        refused_leftover.message.contains("Directory not empty"),
        "foreign leftover refusal is ENOTEMPTY: {refused_leftover:?}"
    );
    assert_eq!(
        fs::read(dir.join("leftover.dir").join("part")).unwrap(),
        b"x",
        "refused recordless Remove preserves foreign subdirectory content intact"
    );
    assert!(dir.exists());
    // Once foreign residue is gone, a lock-only leftover directory removes without ENOTEMPTY.
    fs::remove_dir_all(dir.join("leftover.dir")).unwrap();
    let leftover_rm = step_run::run(
        &home,
        &StepFrame::on("shop", StoreStep::Remove).placement("op-pr4a-step-remove-locks-only"),
    );
    assert!(
        leftover_rm.is_ok(),
        "lock-only leftover Remove succeeds without ENOTEMPTY: {leftover_rm:?}"
    );
    assert!(
        !dir.exists(),
        "lock-only leftover directory removed without ENOTEMPTY"
    );

    // Remove on an already-absent directory is a clean no-op with `removed: false`.
    let absent_rm = step_run::run(
        &home,
        &StepFrame::on("shop", StoreStep::Remove).placement("op-pr4a-step-remove-absent"),
    )
    .unwrap();
    assert!(
        !absent_rm.get_bool("removed"),
        "absent directory reports removed=false"
    );

    // Hard-linked leftover `store.sqlite` (`nlink == 2`): copy proof still gates deletion,
    // and removal X locks the namespace side file rather than refusing link count.
    let outside = home.join("outside-hard.sqlite");
    fs::write(&outside, b"leftover bytes").unwrap();
    fs::create_dir_all(&dir).unwrap();
    fs::hard_link(&outside, &file).unwrap();
    assert_eq!(
        std::os::unix::fs::MetadataExt::nlink(&fs::metadata(&file).unwrap()),
        2
    );
    let unproven_hard = step_run::run(
        &home,
        &StepFrame::on("shop", StoreStep::Remove).placement("op-pr4a-step-remove-unproven"),
    )
    .unwrap_err();
    assert_eq!(
        unproven_hard.code, "Conflict",
        "hard-linked leftover still needs copy proof: {unproven_hard:?}"
    );
    assert!(file.exists(), "unproven Remove never deletes store.sqlite");
    // Deletion itself is covered through `remove_store_dir` (used by `store.connect` sweep and
    // `store.remove`), which uses removal X without link-count checks.
    fs::remove_dir_all(&dir).unwrap();
    assert!(!dir.exists());
    assert_eq!(
        fs::read(&outside).unwrap(),
        b"leftover bytes",
        "other hard link target intact"
    );

    // Same-name create succeeds immediately after removal, and store.remove removes it.
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    assert!(file.is_file(), "same-name create after removal works");
    remove(&home, "shop", LEASES).unwrap();
    assert!(!dir.exists(), "store.remove removes cleanly");

    // Multi-link store.sqlite keeps remove()'s pre-existing Conflict refusal; removing the
    // extra link restores clean removal.
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let outside2 = home.join("outside-hard-2.sqlite");
    fs::hard_link(&file, &outside2).unwrap();
    assert_eq!(
        std::os::unix::fs::MetadataExt::nlink(&fs::metadata(&file).unwrap()),
        2
    );
    let refused_multi = remove(&home, "shop", LEASES);
    assert!(
        refused_multi.as_ref().is_err_and(|r| r.code == "Conflict"),
        "multi-link remove keeps Conflict refusal: {refused_multi:?}"
    );
    assert!(
        file.exists(),
        "refused multi-link remove left store.sqlite in place"
    );
    fs::remove_file(&outside2).unwrap();
    remove(&home, "shop", LEASES).unwrap();
    assert!(
        !dir.exists(),
        "single-link store removes cleanly afterwards"
    );
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    assert!(file.is_file(), "same-name create after high-level remove");
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn recordless_remove_refuses_foreign_entries_and_removes_sidecars() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = make_home("recordless-remove");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let file = paths::store_file(&home, "shop");
    let dir = paths::store_dir(&home, "shop");
    fs::remove_file(&file).unwrap();
    let remove_with = |placement: &str| {
        step_run::run(
            &home,
            &StepFrame::on("shop", StoreStep::Remove).placement(placement),
        )
    };

    // Foreign file (`keep.txt`) with a lock side file: refuses `Failed`/`ENOTEMPTY`, keeps content.
    fs::write(dir.join("store.sqlite.lock"), b"").unwrap();
    fs::write(dir.join("keep.txt"), b"keep me").unwrap();
    let err = remove_with("op-r7-recordless-keep")
        .expect_err("recordless Remove with foreign keep.txt must refuse ENOTEMPTY");
    assert_eq!(err.code, "Failed", "{err:?}");
    assert!(
        err.message.contains("Directory not empty"),
        "recordless foreign refusal is ENOTEMPTY: {err:?}"
    );
    assert_eq!(fs::read(dir.join("keep.txt")).unwrap(), b"keep me");
    assert!(dir.exists());
    fs::remove_file(dir.join("keep.txt")).unwrap();

    // Foreign project records subdir (`project/`): refuses `ENOTEMPTY` and preserves records.
    fs::create_dir(dir.join("project")).unwrap();
    fs::write(dir.join("project").join("record.json"), b"project-records").unwrap();
    let err = remove_with("op-r7-recordless-project")
        .expect_err("recordless Remove with foreign project/ must refuse ENOTEMPTY");
    assert_eq!(err.code, "Failed", "{err:?}");
    assert!(err.message.contains("Directory not empty"), "{err:?}");
    assert_eq!(
        fs::read(dir.join("project").join("record.json")).unwrap(),
        b"project-records"
    );
    fs::remove_dir_all(dir.join("project")).unwrap();

    // `.lock`-named subdirectory is skipped by `remove_locks_and_rmdir` and reaches strict rmdir ENOTEMPTY.
    fs::create_dir(dir.join("nested.lock")).unwrap();
    fs::write(dir.join("nested.lock").join("inside"), b"sidecar dir").unwrap();
    let err = remove_with("op-r7-recordless-dotlock-dir")
        .expect_err("recordless Remove with .lock subdirectory must refuse ENOTEMPTY");
    assert_eq!(err.code, "Failed", "{err:?}");
    assert!(
        err.message.contains("Directory not empty"),
        ".lock subdirectory must reach rmdir ENOTEMPTY, not EISDIR: {err:?}"
    );
    assert_eq!(
        fs::read(dir.join("nested.lock").join("inside")).unwrap(),
        b"sidecar dir"
    );
    fs::remove_dir_all(dir.join("nested.lock")).unwrap();

    // Bare recordless directory with only proven `.incoming` and `.lock` side files: removes cleanly.
    fs::remove_dir_all(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    let placement = "op-r7-recordless-sidecars";
    fs::write(
        format!("{}.project-{}.lock", file.display(), "31".repeat(17)),
        b"",
    )
    .unwrap();
    fs::write(
        format!("{}.branch-{}.lock", file.display(), "11".repeat(17)),
        b"",
    )
    .unwrap();
    step_run::run(
        &home,
        &StepFrame::on(
            "shop",
            StoreStep::Write {
                offset: 0,
                bytes: b"partial".to_vec(),
            },
        )
        .placement(placement),
    )
    .unwrap();
    assert!(dir.join("store.sqlite.incoming").is_file());
    assert!(!file.exists(), "still recordless");
    let removed = remove_with(placement).expect(
        "recordless directory with only proven .incoming and .lock side files removes cleanly",
    );
    assert!(removed.get_bool("removed"));
    assert!(!dir.exists(), "recordless sidecar-only directory removed");

    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn remove_refuses_open_store_and_after_close_removes_completely() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = make_home("remove-open");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let file = paths::store_file(&home, "shop");
    let record = layerfs_store::admin::record::store::StoreRecord::of(&home, "shop").unwrap();
    let identity = layerfs_store::admin::record::identity::identity_in(&record).unwrap();
    let open = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(&file).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &identity.binding,
        identity.cursor_key,
    )
    .unwrap();
    let _ = lock_files_in(&file);
    let refused = remove(&home, "shop", LEASES);
    assert!(
        refused.is_err(),
        "open Store refuses remove before deletion: {refused:?}"
    );
    assert!(file.is_file(), "Store file untouched by refused removal");
    drop(open);
    let ok = remove(&home, "shop", LEASES);
    assert!(ok.is_ok(), "removal succeeds after close: {ok:?}");
    assert!(
        !paths::store_dir(&home, "shop").exists(),
        "Store dir gone, no lock-only directory"
    );
    let users_lock = home.join("store").join(".shop.users.lock");
    assert!(users_lock.is_file(), ".shop.users.lock preserved");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    assert!(file.is_file(), "same-name create after high-level remove");
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn remove_step_with_new_replacement_database_keeps_new_file() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = make_home("remove-new-db");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let file = paths::store_file(&home, "shop");
    let dir = paths::store_dir(&home, "shop");
    let record = layerfs_store::admin::record::store::StoreRecord::of(&home, "shop")
        .unwrap()
        .to_record()
        .clone();
    let mut prep = StepFrame::on("shop", StoreStep::PrepareRemove);
    prep.store_record = Some(record);
    step_run::run(&home, &prep.placement("op-pr4a-replace")).unwrap();
    // Simulate a new DB placed at the canonical path after original was retired.
    fs::remove_file(&file).unwrap();
    fs::write(&file, b"a brand-new database at the old canonical path").unwrap();
    let removed = step_run::run(
        &home,
        &StepFrame::on("shop", StoreStep::Remove).placement("op-pr4a-replace"),
    );
    assert!(removed.is_err(), "changed file identity refuses removal");
    assert_eq!(
        fs::read(&file).unwrap(),
        b"a brand-new database at the old canonical path",
        "new database is never deleted by old removal"
    );
    assert!(dir.exists());
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn restore_as_new_store_install_has_single_link_and_opens_cleanly() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let home = make_home("restore-as-nlink");
    layerfs_home::disk::private_dir(&home.join("store")).unwrap();
    create(&home, &StoreName::parse("src").unwrap(), None).unwrap();
    let src_file = paths::store_file(&home, "src");
    let src_record = layerfs_store::admin::record::store::StoreRecord::of(&home, "src").unwrap();
    let identity = layerfs_store::admin::record::identity::identity_in(&src_record).unwrap();

    let staging = home.join("store/.restore-test");
    fs::create_dir_all(&staging).unwrap();
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
    let staged = staging.join("store.sqlite");
    fs::copy(&src_file, &staged).unwrap();

    let record = layerfs_store::admin::record::store::StoreRecord::restored(
        "copy",
        layerfs_home::names::HOST_MACHINE,
        &identity.binding,
        &identity.cursor_key,
    );
    let home_lock = layerfs_home::lock::home::take(&home).unwrap();
    let related = layerfs_store::Related {
        store_idle: |_, _| Ok(()),
        store_idle_except: None,
        can_remove_project: |_, _| Ok(()),
    };
    layerfs_store::backup::jobs::restore::install(
        &home, "copy", "bucket", None, &record, &staged, related,
    )
    .unwrap();
    drop(home_lock);

    let destination = paths::store_file(&home, "copy");
    assert!(
        !staged.exists(),
        "staged link unlinked before Store X released"
    );
    assert_eq!(fs::metadata(&destination).unwrap().nlink(), 1);
    let cfg = || {
        PersistenceConfig::sqlite(&destination)
            .with_sqlite_profile(SqlitePersistenceProfile::Normal)
    };
    let writable = SqliteHandles::open_writable(cfg(), &identity.binding, identity.cursor_key)
        .expect("fresh writable Session opens restored Store");
    drop(writable);
    let read_only = SqliteHandles::open_read_only(cfg(), &identity.binding, identity.cursor_key)
        .expect("fresh read-only Session opens restored Store");
    drop(read_only);
    fs::remove_dir_all(&home).unwrap();
}

struct ModeGuard(PathBuf);

impl Drop for ModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

#[test]
fn remove_drains_dot_lock_subdirectory_before_record() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = make_home("dot-lock-dir");
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let dir = paths::store_dir(&home, "shop");
    let dot_lock_dir = dir.join("foo.lock");
    fs::create_dir(&dot_lock_dir).unwrap();
    fs::write(
        dot_lock_dir.join("inner"),
        b"payload inside a .lock directory",
    )
    .unwrap();
    fs::write(dir.join("extra.lock"), b"").unwrap();

    let removed = remove(&home, "shop", LEASES)
        .expect("removal drains a `.lock`-named subdirectory before deleting record");
    assert_eq!(removed.get_text("outcome"), Some("removed"));
    assert!(
        !dir.exists(),
        "Store directory removed with no EISDIR leftover"
    );
    assert!(
        !paths::store_record(&home, "shop").exists(),
        "record removed inside drained directory"
    );
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn restore_as_new_store_staging_unlink_failure_reports_published_store() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skip permission-denied unlink test under uid 0");
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    let home = make_home("restore-unlink-fail");
    layerfs_home::disk::private_dir(&home.join("store")).unwrap();
    create(&home, &StoreName::parse("src").unwrap(), None).unwrap();
    let src_file = paths::store_file(&home, "src");
    let src_record = layerfs_store::admin::record::store::StoreRecord::of(&home, "src").unwrap();
    let identity = layerfs_store::admin::record::identity::identity_in(&src_record).unwrap();

    let staging = home.join("staging-dir");
    fs::create_dir(&staging).unwrap();
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
    let staged = staging.join("store.sqlite");
    fs::copy(&src_file, &staged).unwrap();
    let _perm_guard = ModeGuard(staging.clone());
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o500)).unwrap();

    let record = layerfs_store::admin::record::store::StoreRecord::restored(
        "copy",
        layerfs_home::names::HOST_MACHINE,
        &identity.binding,
        &identity.cursor_key,
    );
    let related = layerfs_store::Related {
        store_idle: |_, _| Ok(()),
        store_idle_except: None,
        can_remove_project: |_, _| Ok(()),
    };
    let err = layerfs_store::backup::jobs::restore::install(
        &home, "copy", "bucket", None, &record, &staged, related,
    )
    .expect_err("staging unlink failure after record publication must refuse");
    assert!(
        err.message.contains("is installed")
            && err.message.contains("staging file")
            && err.message.contains("remains"),
        "refusal must state Store installed and staging remains: {err:?}"
    );
    let destination = paths::store_file(&home, "copy");
    assert!(destination.is_file(), "installed Store file stays in place");
    assert!(
        paths::store_record(&home, "copy").is_file(),
        "published Store record stays visible"
    );
    assert!(
        staged.exists(),
        "staging link that could not be unlinked remains"
    );
}

#[test]
fn local_store_remove_refuses_symlink_store_dir_without_unlinking() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = make_home("symlink-remove-refuse");
    layerfs_home::disk::private_dir(&home.join("store")).unwrap();
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let dir = paths::store_dir(&home, "shop");
    let kept_db = dir.join("store.sqlite.kept");
    fs::rename(dir.join("store.sqlite"), &kept_db).unwrap();
    let kept_bytes = fs::read(&kept_db).unwrap();
    assert!(!kept_bytes.is_empty());
    let target = home.join("target-shop-real");
    fs::rename(&dir, &target).unwrap();
    std::os::unix::fs::symlink(&target, &dir).unwrap();
    assert!(fs::symlink_metadata(&dir).unwrap().file_type().is_symlink());
    assert!(target.join("store.sqlite.kept").is_file());
    assert!(target.join("record.json").is_file());

    let err = remove(&home, "shop", LEASES)
        .expect_err("local store.remove on a symlinked Store directory must refuse");
    assert_eq!(err.code, "Failed", "refusal code: {err:?}");
    assert!(
        err.message.contains("did not finish")
            && err.message.contains("expected Store directory")
            && err.message.contains("stays"),
        "expected Failed unfinished expected Store directory refusal, got: {err:?}"
    );
    assert!(
        fs::symlink_metadata(&dir)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false),
        "symlink at store/shop must remain, never unlinked"
    );
    assert_eq!(
        fs::read(target.join("store.sqlite.kept")).unwrap(),
        kept_bytes,
        "target database file must remain intact"
    );
    assert!(
        target.join("record.json").is_file(),
        "target Store record must remain intact"
    );

    fs::remove_file(&dir).unwrap();
    fs::remove_dir_all(&target).unwrap();
    fs::remove_dir_all(&home).unwrap();
}
