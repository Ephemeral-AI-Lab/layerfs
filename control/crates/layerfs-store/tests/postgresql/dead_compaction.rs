//! A dead compaction on a PostgreSQL Store whose server cannot say how its
//! run ended (layerfs-project#373 N10): the write call that would settle it
//! refuses with the server's own error and code, never `Busy`, and keeps
//! the `op`.
//!
//! The unreachable case needs no server (a closed loopback port). The
//! refused-database case needs one: set `LAYERFS_TEST_POSTGRES_URL` to a
//! libpq connection string or URL; without it that case reports NOT_RUN.
use layerfs_home::disk;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::leftovers::{clean, Caller};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::Related;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::server;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-pg-dead-compaction-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    disk::ensure(&dir).unwrap();
    dir
}

/// Nothing else uses the Store.
fn idle() -> Related {
    Related {
        store_idle: |_, _| Ok(()),
        store_idle_except: None,
        can_remove_project: |_, _| Ok(()),
    }
}

/// Store `pgs` of a fresh home connected to `login`'s address, holding a
/// dead compaction `op` (its owner gone) at `build`; then the cleanup a
/// maintenance call runs first, which settles it.
fn settle_dead_compaction(tag: &str, login: &server::Login) -> (PathBuf, SdkRefusal) {
    let home = home(tag);
    layerfs_store::backend::postgresql::login::save(&home, "pgs", &login.password).unwrap();
    let dead = SdkValue::map([
        ("id", SdkValue::text("op-dead-compaction")),
        ("name", SdkValue::text("store.compact")),
        ("phase", SdkValue::text("build")),
        ("args", SdkValue::Null),
        ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(true)),
    ]);
    StoreRecord::connected("pgs", &login.address, &login.user, "layerfs", "local")
        .with("op", dead)
        .write(&home)
        .unwrap();
    let refusal = clean(&home, "pgs", Caller::before(idle()), None)
        .expect_err("a dead compaction whose server cannot say how it ended is kept");
    let kept = StoreRecord::of(&home, "pgs").unwrap().op();
    assert_eq!(
        kept.as_ref().map(|op| op.id()),
        Some("op-dead-compaction"),
        "the op stays: {kept:?}"
    );
    (home, refusal)
}

#[test]
fn a_dead_compaction_on_an_unreachable_server_keeps_its_error() {
    let login = server::Login {
        address: "postgresql://127.0.0.1:1/postgres?sslmode=disable".to_owned(),
        user: "postgres".to_owned(),
        password: "unused".to_owned(),
    };
    let (home, refusal) = settle_dead_compaction("unreachable", &login);
    let _ = std::fs::remove_dir_all(&home);
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert!(
        refusal.message.contains("PostgreSQL server unreachable"),
        "the server's own error: {refusal:?}"
    );
    assert_eq!(
        refusal.detail.get_text("op"),
        Some("op-dead-compaction"),
        "{refusal:?}"
    );
}

#[test]
fn a_dead_compaction_whose_database_is_refused_keeps_its_error() {
    let Ok(source) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    // a database the server does not have: it refuses the connection
    let absent = server::database_url(&source, "lfs_no_such_database_373");
    let login = server::login(&absent);
    let (home, refusal) = settle_dead_compaction("denied", &login);
    let _ = std::fs::remove_dir_all(&home);
    assert_eq!(refusal.code, "Denied", "{refusal:?}");
    assert!(
        refusal
            .message
            .contains("PostgreSQL server refused the connection"),
        "the server's own error: {refusal:?}"
    );
}
