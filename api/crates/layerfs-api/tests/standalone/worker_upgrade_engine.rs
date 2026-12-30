//! `store.upgrade` end to end through the engine (#804 §11 B, H, K, M).
//!
//! **Needs W1's engine** (`layerfs_persistence::upgrade`): on a branch where
//! its entry points are the skeleton's stubs ("not implemented") every test
//! here fails; they run at integration. The SQLite files of other formats
//! for the `format` display (M) are copies of a current Store whose header
//! `user_version` is rewritten: a display test, never an upgrade test.
// Exercises the Unix worker server and its Store operations.
#![cfg(unix)]
#[path = "../support/postgres_url.rs"]
mod postgres_url;
#[path = "../support/root.rs"]
mod root;
#[path = "../support/worker_store.rs"]
mod worker_store;

use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use layerfs_home::reply::events::{Events, Stop};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::store::StoreRecord;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use worker_store::{placed, scratch};

/// A home with sqlite Store `shop` on native, or `None` where this
/// filesystem cannot hold a directly opened Store.
fn home_with_shop(tag: &str) -> Option<PathBuf> {
    let home = scratch(tag).join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    layerfs_home::disk::open(&home).unwrap();
    match layerfs_store::backend::sqlite::create::create(
        &home,
        &StoreName::parse("shop").unwrap(),
        None,
    ) {
        Ok(_) => Some(home),
        Err(refusal) if refusal.message.contains("does not carry SQLite locks") => {
            eprintln!("NOT RUN: this filesystem cannot hold a directly opened Store: {refusal:?}");
            None
        }
        Err(refusal) => panic!("store.create: {refusal:?}"),
    }
}

/// Rewrites the header `user_version` (4 bytes, big-endian, at offset 60)
/// of the closed SQLite file at `path`.
fn set_user_version(path: &Path, version: u32) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[60..64].copy_from_slice(&version.to_be_bytes());
    std::fs::write(path, bytes).unwrap();
}

fn upgrade_with(
    home: &Path,
    stop: &Arc<AtomicBool>,
) -> (Result<SdkValue, SdkRefusal>, Vec<String>) {
    let mut seen = Vec::new();
    let mut sink = |event: SdkValue| {
        if let Some(phase) = event.get("progress").and_then(|p| p.get_text("phase")) {
            seen.push(phase.to_owned());
        }
    };
    let mut events = Events::with_stop(&mut sink, Stop::from_flag(Arc::clone(stop)));
    let outcome = layerfs_store::upgrade::upgrade_with(
        home,
        &mut events,
        "shop",
        layerfs_store::StoreUsers::related(&layerfs_sandbox::users::STORE),
    );
    (outcome, seen)
}

fn get_format(home: &Path) -> SdkValue {
    let mut sink = |_| {};
    let with = layerfs_store::admin::status::get::With {
        live: false,
        stats: false,
        format: true,
    };
    let got = layerfs_store::admin::status::get::get(
        home,
        &mut Events::new(&mut sink),
        "shop",
        with,
        layerfs_sandbox::users::reads(),
    )
    .unwrap();
    got.get("format").cloned().unwrap()
}

/// B (current, needs W1): a current Store answers `current`, every key
/// present, nothing written to the file, the operation dropped.
#[test]
fn needs_w1_a_current_store_answers_current_and_changes_nothing() {
    let Some(home) = home_with_shop("current") else {
        return;
    };
    let before = std::fs::read(paths::store_file(&home, "shop")).unwrap();
    let (outcome, phases) = upgrade_with(&home, &Arc::new(AtomicBool::new(false)));
    let answer = outcome.expect("a current Store is current");
    assert_eq!(answer.get_text("outcome"), Some("current"), "{answer:?}");
    assert_eq!(answer.get_text("store"), Some("shop"));
    assert_eq!(answer.get_text("engine"), Some("sqlite"));
    assert_eq!(answer.get_int("format_before"), Some(5));
    assert_eq!(answer.get_int("format_after"), Some(5));
    assert_eq!(answer.get("steps"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(answer.get("warnings"), Some(&SdkValue::List(Vec::new())));
    assert!(phases.first().is_none_or(|p| p == "check"), "{phases:?}");
    assert!(StoreRecord::of(&home, "shop").unwrap().op().is_none());
    assert_eq!(
        std::fs::read(paths::store_file(&home, "shop")).unwrap(),
        before
    );
}

/// H (needs W1): a stop asked for before the run returns `Stopped` with
/// `{ phase: "check", committed: false, where: HOST_MACHINE }`, the file
/// unchanged and the operation dropped.
#[test]
fn needs_w1_a_cancel_before_commit_changes_nothing() {
    let Some(home) = home_with_shop("cancel") else {
        return;
    };
    let file = paths::store_file(&home, "shop");
    let before = std::fs::read(&file).unwrap();
    let (outcome, _) = upgrade_with(&home, &Arc::new(AtomicBool::new(true)));
    let refusal = outcome.unwrap_err();
    assert_eq!(refusal.code, "Stopped", "{refusal:?}");
    assert_eq!(refusal.detail.get_text("phase"), Some("check"));
    assert_eq!(
        refusal.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(
        refusal.detail.get_text("where"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert_eq!(
        layerfs_home::reply::outcome::public_code(&refusal.code),
        "Stopped"
    );
    assert!(StoreRecord::of(&home, "shop").unwrap().op().is_none());
    assert_eq!(std::fs::read(&file).unwrap(), before);
}

/// M (needs W1): `--with format` for a current, an unsupported and a newer
/// Store, each a Store this build refuses to open but the current one;
/// `--with stats` (which opens it) fails on them.
#[test]
fn needs_w1_the_format_section_reads_every_status() {
    let Some(home) = home_with_shop("formats") else {
        return;
    };
    let file = paths::store_file(&home, "shop");
    let current = get_format(&home);
    assert_eq!(current.get_int("version"), Some(5), "{current:?}");
    assert_eq!(current.get_text("status"), Some("current"));
    assert_eq!(current.get("fix"), Some(&SdkValue::Null));
    for (raw, version, status, fix) in [
        (36, Some(2), "unsupported", None),
        (56, Some(3), "unsupported", None),
        (76, Some(4), "unsupported", None),
        (16, Some(1), "unsupported", None),
        (200, None, "newer", None),
    ] {
        set_user_version(&file, raw);
        let format = get_format(&home);
        assert_eq!(format.get_text("status"), Some(status), "{raw}: {format:?}");
        assert_eq!(format.get_int("latest"), Some(5));
        if let Some(version) = version {
            assert_eq!(format.get_int("version"), Some(version), "{format:?}");
        }
        assert_eq!(format.get_text("fix"), fix, "{format:?}");
        // the open this build refuses
        let mut sink = |_| {};
        let with = layerfs_store::admin::status::get::With {
            live: false,
            stats: true,
            format: false,
        };
        let stats = layerfs_store::admin::status::get::get(
            &home,
            &mut Events::new(&mut sink),
            "shop",
            with,
            layerfs_sandbox::users::reads(),
        );
        assert!(stats.is_err(), "{raw}: {stats:?}");
        layerfs_store::close_idle(std::time::Duration::ZERO);
    }
}

/// M through a worker (needs W1): `store get --with format` reads the
/// file under the worker's root with `store.format`.
#[test]
fn needs_w1_the_format_of_a_store_on_a_machine_is_read_by_its_worker() {
    let fixture = placed("worker-format", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    set_user_version(&paths::store_file(&fixture.root, "shop"), 36);
    let format = get_format(&fixture.home);
    assert_eq!(format.get_text("status"), Some("unsupported"), "{format:?}");
    assert_eq!(format.get_int("version"), Some(2));
    assert_eq!(format.get("fix"), Some(&SdkValue::Null), "{format:?}");
    fixture.remove();
}

#[test]
fn an_old_format_cannot_settle_an_upgrade_that_has_not_entered_the_worker() {
    let fixture = placed("upgrade-delay", |_, _| {});
    set_user_version(&paths::store_file(&fixture.root, "shop"), 16);
    let probe = |op: &str| {
        let args = SdkValue::map([
            ("store", SdkValue::text("shop")),
            ("recover_upgrade", SdkValue::text(op)),
        ]);
        layerfs_store::upgrade::format_in_worker(&fixture.root, &args)
    };
    assert_eq!(probe("delayed").unwrap_err().code, "Busy");
    let args = SdkValue::map([
        ("store", SdkValue::text("shop")),
        ("store_record", worker_store::store_record(&fixture.home)),
        ("op", SdkValue::text("delayed")),
    ]);
    let result = layerfs_store::upgrade::in_worker(&fixture.root, &args, &mut |_| Ok(()));
    assert_eq!(result.unwrap_err().code, "Unsupported");
    assert_eq!(
        probe("delayed").unwrap().get_text("status"),
        Some("unsupported")
    );
    assert_eq!(probe("other").unwrap_err().code, "Busy");
    fixture.remove();
}

#[test]
fn delayed_worker_upgrade_refuses_a_replacement_before_accepting_current() {
    let former = placed("upgrade-former", |_, _| {});
    let args = SdkValue::map([
        ("store", SdkValue::text("shop")),
        ("store_record", worker_store::store_record(&former.home)),
        ("op", SdkValue::text("op-replaced")),
    ]);
    let next = placed("upgrade-replaced", |_, _| {});
    let file = paths::store_file(&former.root, "shop");
    std::fs::rename(paths::store_file(&next.root, "shop"), &file).unwrap();
    let attempt = || {
        let before = std::fs::read(&file).unwrap();
        let refusal =
            layerfs_store::upgrade::in_worker(&former.root, &args, &mut |_| Ok(())).unwrap_err();
        assert_eq!(std::fs::read(&file).unwrap(), before);
        refusal
    };
    let refusal = attempt();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(refusal.message.contains("replaced"), "{refusal:?}");

    // Unsupported schemas still receive the engine's format diagnostic.
    set_user_version(&file, 16);
    assert_eq!(attempt().code, "Unsupported");
    former.remove();
    next.remove();
}

/// The worker route (needs W1): a current Store on a machine is upgraded
/// by its worker, which sends its phases back; the caller's operation is
/// dropped and no lease is left.
#[test]
fn needs_w1_a_store_on_a_machine_is_upgraded_by_its_worker() {
    let fixture = placed("worker-upgrade", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let (outcome, phases) = upgrade_with(&fixture.home, &Arc::new(AtomicBool::new(false)));
    let answer = outcome.expect("the worker upgrades the Store");
    assert_eq!(answer.get_text("outcome"), Some("current"), "{answer:?}");
    assert!(phases.first().is_none_or(|p| p == "check"), "{phases:?}");
    assert!(StoreRecord::of(&fixture.home, "shop")
        .unwrap()
        .op()
        .is_none());
    fixture.remove();
}

#[test]
fn needs_w1_a_panicking_event_callback_unwinds_the_worker_watcher() {
    use layerfs_home::record::intent::Standing;
    let fixture = placed("worker-upgrade-panic", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut sink = |event: SdkValue| {
            if event.get("progress").is_some() {
                panic!("upgrade event callback panicked");
            }
        };
        layerfs_store::upgrade::upgrade_with(
            &fixture.home,
            &mut Events::new(&mut sink),
            "shop",
            layerfs_store::StoreUsers::related(&layerfs_sandbox::users::STORE),
        )
    }));
    assert!(panicked.is_err());
    let left = StoreRecord::of(&fixture.home, "shop")
        .unwrap()
        .op()
        .expect("panicked worker upgrade leaves an unresolved intent");
    assert_eq!(left.standing(), Standing::Unresolved);
    assert!(left.uncertain());
    assert!(!left.owner_alive());
    assert_eq!(
        left.blocks("store", "shop", "store get", "store upgrade")
            .unwrap_err()
            .code,
        "Unresolved"
    );
    fixture.remove();
}

/// K (needs W1): a backup of a schema version 1 Store, or of one written
/// before LayerFS 2.0.0, is refused by name, in the engine's words, and
/// nothing is installed.
#[test]
fn needs_w1_an_old_backup_is_refused_by_name() {
    for (user_version, words) in [
        (16, "schema version 1"),
        (42, layerfs_persistence::OLD_STORE_UPGRADER),
        (62, layerfs_persistence::OLD_STORE_UPGRADER),
        (82, layerfs_persistence::OLD_STORE_UPGRADER),
    ] {
        old_backup_is_refused(user_version, words);
    }
}

fn old_backup_is_refused(user_version: u32, words: &str) {
    use layerfs_store::backup::bucket::{pieces, Limits, Metadata};
    use layerfs_store::backup::providers::local_folder::LocalFolder;
    let Some(home) = home_with_shop(&format!("restore-{user_version}")) else {
        return;
    };
    let record = StoreRecord::of(&home, "shop").unwrap();
    let identity = layerfs_store::admin::record::identity::identity_in(&record).unwrap();
    let copy = home.join("copy.sqlite");
    std::fs::copy(paths::store_file(&home, "shop"), &copy).unwrap();
    set_user_version(&copy, user_version);
    let remote = home.join("remote");
    std::fs::create_dir_all(&remote).unwrap();
    let limits = Limits {
        max_file: 1 << 30,
        max_request: 1 << 30,
        piece_size: 1 << 30,
    };
    let driver = LocalFolder::new(&remote, limits).unwrap();
    let binding = layerfs_store::backup::bucket::pieces::hex(&identity.binding);
    let metadata = Metadata::from([(
        layerfs_store::backup::copy::object::BINDING.to_owned(),
        binding,
    )]);
    pieces::upload(&driver, "old/store.sqlite", &copy, &metadata).unwrap();
    let restored = home.join("restored");
    std::fs::create_dir_all(&restored).unwrap();
    std::fs::set_permissions(&restored, std::fs::Permissions::from_mode(0o700)).unwrap();
    let destination = restored.join("store.sqlite");
    let failure =
        layerfs_store::backup::copy::load(&driver, "old", &destination, identity.cursor_key)
            .unwrap_err();
    // A load installs as the daemons' user (uid 0 on Linux) and checks that
    // before it reads the copy's format: under another user it never
    // reaches the refusal this case is about.
    if failure.cause.contains("must run as user") {
        eprintln!("NOT_RUN: {}", failure.cause);
        assert!(!destination.exists());
        return;
    }
    assert!(failure.cause.contains(words), "{}", failure.cause);
    assert!(!failure.cause.contains("store_blocks"), "{}", failure.cause);
    assert!(!destination.exists());
}

/// PostgreSQL (needs W1 and `LAYERFS_TEST_POSTGRES_URL`, the URL form): a
/// current Store in its own schema answers `current` with the PostgreSQL
/// phases' first, its format section is `current` at 4, and the operation
/// is dropped.
#[test]
fn needs_w1_a_current_postgresql_store_answers_current() {
    use layerfs_history::HistoryCatalogConfig;
    use layerfs_persistence::{PostgresHandles, PostgresSelection};
    use layerfs_storage::StoragePolicy;
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let schema = format!("upg_{}", std::process::id());
    let handles = PostgresHandles::create(
        &PostgresSelection::new(&url, &schema),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"w2-804-upgrade".to_vec(),
            cursor_key: [3; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    drop(handles);
    let home = scratch("pg-current").join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    layerfs_home::disk::open(&home).unwrap();
    let pg = postgres_url::TestPostgres::parse(&url);
    layerfs_store::backend::postgresql::login::save(&home, "shop", &pg.password).unwrap();
    StoreRecord::connected("shop", &pg.address, &pg.user, &schema, "off")
        .with("binding", SdkValue::Bytes(b"w2-804-upgrade".to_vec()))
        .with("cursor", SdkValue::Bytes([3; 32].to_vec()))
        .write(&home)
        .unwrap();
    let (outcome, phases) = upgrade_with(&home, &Arc::new(AtomicBool::new(false)));
    let answer = outcome.expect("a current PostgreSQL Store is current");
    assert_eq!(answer.get_text("outcome"), Some("current"), "{answer:?}");
    assert_eq!(answer.get_text("engine"), Some("postgresql"));
    assert_eq!(answer.get_int("format_after"), Some(8));
    assert!(phases.first().is_none_or(|p| p == "check"), "{phases:?}");
    assert!(StoreRecord::of(&home, "shop").unwrap().op().is_none());
    let format = get_format(&home);
    assert_eq!(format.get_text("status"), Some("current"), "{format:?}");
    assert_eq!(format.get_int("version"), Some(8));
}

/// `store list --with stats --with format` (needs W1): a Store whose size
/// cannot be read (a sidecar that is a symlink loop) does not blank the
/// format of the next Store on the same machine.
#[test]
fn needs_w1_a_failed_size_does_not_blank_later_formats() {
    let Some(home) = home_with_shop("list-size") else {
        return;
    };
    let name = StoreName::parse("a").unwrap();
    layerfs_store::backend::sqlite::create::create(&home, &name, None).unwrap();
    let wal = format!("{}-wal", paths::store_file(&home, "a").display());
    let _ = std::fs::remove_file(&wal);
    std::os::unix::fs::symlink(&wal, &wal).unwrap();
    let listed = layerfs_store::admin::status::list::list_with(
        &home,
        None,
        true,
        true,
        layerfs_sandbox::users::reads(),
    )
    .unwrap();
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("{listed:?}");
    };
    let item = |name: &str| {
        (items.iter())
            .find(|item| item.get_text("store") == Some(name))
            .unwrap()
    };
    // the size read of `a` failed (not an unreached machine)
    assert_eq!(item("a").get("size"), Some(&SdkValue::Null));
    let shop = item("shop");
    let format = shop.get("format").unwrap();
    assert_eq!(format.get_text("status"), Some("current"), "{format:?}");
}
