//! `store list --with stats,format` waits on each server once (#1287):
//! PostgreSQL Stores are probed by server (host and port), the servers at
//! the same time, and a server that did not answer is not dialled again for
//! its other Stores. Five Stores on two silent servers cost about one dial
//! limit, not five; a sqlite Store beside them answers as before, and the
//! items keep their order.
use layerfs_api::home::{paths, write_entity};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, method: &str, fields: &[(&str, SdkValue)]) -> SdkValue {
    let args = SdkValue::Map(
        fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), method, args, &mut |_| {})
        .unwrap_or_else(|r| panic!("{method}: {r:?}"))
}

/// A server that accepts every socket and never answers, as a host that
/// dropped off the network behind a live port does: its port. The thread
/// holds what it accepts and ends with the test process; nothing waits on
/// it.
fn silent_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    port
}

/// The Stores' dial limit (`connect_timeout`), in seconds: shorter than the
/// 5 s of a URL that names none, which `doctors/targets.rs` waits out.
const LIMIT: u64 = 2;

/// A PostgreSQL Store record `name` at `port` on this computer, its
/// password saved (`store connect` refuses a server that does not answer).
fn postgresql_store(home: &Path, name: &str, port: u16) {
    let url =
        format!("postgresql://127.0.0.1:{port}/{name}?sslmode=disable&connect_timeout={LIMIT}");
    layerfs_store::backend::postgresql::login::save(home, name, "pw").unwrap();
    write_entity(
        &paths::store_record(home, name),
        &SdkValue::map([
            ("name", t(name)),
            ("kind", t("postgresql")),
            ("url", t(&url)),
            ("user", t("owner")),
            ("schema", t("layerfs")),
            ("synchronous_commit", t("local")),
            ("binding", SdkValue::Bytes(vec![1; 16])),
            ("cursor", SdkValue::Bytes(vec![7; 32])),
        ]),
    )
    .unwrap();
}

fn home(tag: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("layerfs-list-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    crate::root::made(&home);
    call(&home, "home.init", &[]);
    home
}

#[test]
fn stores_on_silent_servers_cost_one_dial_limit_per_server() {
    let limit = Duration::from_secs(LIMIT);
    let home = home("silent");
    let (first, second) = (silent_server(), silent_server());
    for name in ["a1", "a2", "a3"] {
        postgresql_store(&home, name, first);
    }
    for name in ["b1", "b2"] {
        postgresql_store(&home, name, second);
    }
    call(&home, "store.create", &[("name", t("m"))]);
    let started = Instant::now();
    let listed = call(
        &home,
        "store.list",
        &[
            ("with", SdkValue::List(vec![t("stats"), t("format")])),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    let took = started.elapsed();
    // one dial limit for both servers together: one after another, or
    // once per Store, would be two or five
    assert!(took >= limit, "no server was waited on: {took:?}");
    assert!(took < limit * 2, "{took:?}");
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("{listed:?}")
    };
    let names: Vec<_> = items.iter().map(|item| item.get_text("store")).collect();
    let want = ["a1", "a2", "a3", "b1", "b2", "m"].map(Some);
    assert_eq!(names, want, "{listed:?}");
    for item in items {
        let format = item.get("format").expect("a format section");
        if item.get_text("store") == Some("m") {
            assert_eq!(format.get_text("status"), Some("current"), "{item:?}");
            assert!(
                matches!(item.get("size"), Some(SdkValue::Int(_))),
                "{item:?}"
            );
        } else {
            assert_eq!(format.get_text("status"), Some("unknown"), "{item:?}");
            assert_eq!(format.get("version"), Some(&SdkValue::Null), "{item:?}");
            assert_eq!(item.get("size"), Some(&SdkValue::Null), "{item:?}");
        }
    }
    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(home);
}
