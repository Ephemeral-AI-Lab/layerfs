//! A Store call whose machine's worker is of another build (#536 §9
//! `worker.hello`) is refused before it is sent, naming the call that
//! replaces the worker and closes the machine's Sandboxes, `machine start`
//! (#535 D11; 2026-12-09), in words only: no runnable `fix` (review F5).
//! The same holds for `store compact` and for a recorded worker that does
//! not answer; a machine with no worker recorded (stopped) keeps its fix.
use layerfs_api::home::{self, paths, write_record};
use layerfs_api::worker::{read_frame, read_frame_within, write_frame, MAX_HELLO};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

#[test]
fn a_store_call_to_an_old_worker_names_start_and_sends_nothing() {
    let home = std::env::temp_dir().join(format!("layerfs-mismatch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    home::open(&home).unwrap();
    let store = SdkValue::map([
        ("name", t("shop")),
        ("kind", t("sqlite")),
        ("binding", SdkValue::Bytes(vec![7; 16])),
        ("cursor", SdkValue::Bytes(vec![8; 32])),
        ("profile", t("normal")),
        ("machine", t("box")),
    ]);
    write_record(&paths::store_record(&home, "shop"), &store).unwrap();
    let project = SdkValue::map([("name", t("api"))]);
    write_record(&paths::project_record(&home, "shop", "api"), &project).unwrap();
    let machine = SdkValue::map([
        ("name", t("box")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-00000000-box")),
    ]);
    write_record(&paths::machine_record(&home, "box"), &machine).unwrap();

    // an old worker: its hello is `{ ready: true }`, with no protocol
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, received) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let _ = read_frame_within(&mut stream, MAX_HELLO);
        let ready = SdkValue::map([("ready", SdkValue::Bool(true))]);
        write_frame(&mut stream, &ready).unwrap();
        let _ = sent.send(read_frame(&mut stream).ok().flatten());
    });
    let worker = SdkValue::map([("address", t(&address.to_string())), ("secret", t("k"))]);
    write_record(&paths::worker_record(&home, "box"), &worker).unwrap();

    let args = SdkValue::map([
        ("project", t("shop/api")),
        ("branch", t("main")),
        ("path", t("/a")),
    ]);
    let refusal = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "file.read",
        args,
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    let message = &refusal.message;
    assert!(!message.contains("machine stop"), "{message}");
    assert!(message.contains("`layerfs machine start box`"), "{message}");
    let fix = refusal.detail.get_text("fix");
    assert_eq!(fix, None, "no runnable fix (review F5): {refusal:?}");
    assert!(refusal.detail.get("expected").is_some(), "{refusal:?}");
    let request = received.recv_timeout(Duration::from_secs(15)).unwrap();
    assert!(request.is_none(), "the old worker got {request:?}");
    std::fs::remove_dir_all(home).unwrap();
}

/// A home with sqlite Store `shop` on lima machine `box`, whose worker
/// record names `address` (none: no worker recorded); `stopped`: the
/// machine's record says a stop stopped it.
fn home_on(tag: &str, address: Option<std::net::SocketAddr>, stopped: bool) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("layerfs-mm-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    home::open(&home).unwrap();
    let store = SdkValue::map([
        ("name", t("shop")),
        ("kind", t("sqlite")),
        ("binding", SdkValue::Bytes(vec![7; 16])),
        ("cursor", SdkValue::Bytes(vec![8; 32])),
        ("profile", t("normal")),
        ("machine", t("box")),
    ]);
    write_record(&paths::store_record(&home, "shop"), &store).unwrap();
    let mut machine = SdkValue::map([
        ("name", t("box")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-00000000-box")),
    ]);
    if stopped {
        machine = layerfs_home::disk::with_field(machine, "state", t("stopped"));
    }
    write_record(&paths::machine_record(&home, "box"), &machine).unwrap();
    if let Some(address) = address {
        let worker = SdkValue::map([("address", t(&address.to_string())), ("secret", t("k"))]);
        write_record(&paths::worker_record(&home, "box"), &worker).unwrap();
    }
    home
}

/// An old worker on a loopback port: its hello is `{ ready: true }`, with
/// no protocol; it answers nothing after.
fn old_worker() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = read_frame_within(&mut stream, MAX_HELLO);
            let ready = SdkValue::map([("ready", SdkValue::Bool(true))]);
            let _ = write_frame(&mut stream, &ready);
            let _ = read_frame(&mut stream);
        }
    });
    address
}

fn compact(home: &std::path::Path) -> layerfs_protocol::sdk::SdkRefusal {
    let args = SdkValue::map([("store", t("shop"))]);
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        "store.compact",
        args,
        &mut |_| {},
    )
    .unwrap_err()
}

/// Review F5 on the Store paths (`with_store_fix`, the executor's
/// `stopped`): `store compact` on a machine whose worker is of another
/// build, or whose recorded worker does not answer (nothing listens on its
/// port), is refused `Unavailable` with no runnable `fix`, its message
/// saying what `machine start` with the right CLI does; a machine with no
/// worker recorded, or whose record says it is stopped (a `worker.json`
/// left behind that nothing answers), keeps the fix `layerfs machine start
/// box`.
#[test]
fn store_compact_hands_back_machine_start_only_for_a_stopped_machine() {
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    for (tag, address) in [("old", Some(old_worker())), ("silent", Some(closed))] {
        let home = home_on(tag, address, false);
        let refusal = compact(&home);
        assert_eq!(refusal.code, "Unavailable", "{tag}: {refusal:?}");
        let fix = refusal.detail.get_text("fix");
        assert_eq!(fix, None, "{tag}: no runnable fix (review F5): {refusal:?}");
        let message = &refusal.message;
        assert!(
            message.contains(
                "with the CLI you mean to use replaces the worker and closes box's Sandboxes"
            ),
            "{tag}: {message}"
        );
        std::fs::remove_dir_all(home).unwrap();
    }
    for (tag, address) in [("stopped", None), ("stale", Some(closed))] {
        let home = home_on(tag, address, true);
        let refusal = compact(&home);
        assert_eq!(refusal.code, "Unavailable", "{tag}: {refusal:?}");
        let fix = refusal.detail.get_text("fix");
        assert_eq!(fix, Some("layerfs machine start box"), "{tag}: {refusal:?}");
        std::fs::remove_dir_all(home).unwrap();
    }
}
