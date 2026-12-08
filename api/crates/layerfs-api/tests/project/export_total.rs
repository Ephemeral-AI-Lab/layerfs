//! H1: `project.export` progress carries a `total`, the pinned node's
//! recorded logical bytes read with the node's one record (no pre-scan).
//! Every event's `total` is at least its `done`; the first `export` event
//! carries it; `finalize` sends `done == total` = the bytes written. Covers a
//! plain tree (exact from the first event), a tree with a hard link, a tree
//! with a hidden path (the export ends below the estimate), and the worker
//! route, both a real worker and a stand-in that sends an estimate below the
//! bytes it streams.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_api::worker;
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lfs-total-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn private_home(tag: &str) -> PathBuf {
    let home = tempdir(tag);
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    home::open(&home).unwrap();
    home
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .unwrap_or_else(|r| panic!("{name}: {r:?}"))
}

fn init(home: &Path, source: &Path) {
    call(home, "store.create", &[("name", t("shop"))]);
    call(
        home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
}

/// One progress event: `(phase, done, total)`.
type Event = (String, Option<i64>, Option<i64>);

/// `project.export shop/app` into `dest`: its answer and its progress
/// events.
fn export(home: &Path, dest: &Path) -> (SdkValue, Vec<Event>) {
    let mut events = Vec::new();
    let answer = layerfs_api::call(
        Some(crate::root::root_of(home)),
        "project.export",
        SdkValue::map([
            ("project", t("shop/app")),
            ("destination", t(&dest.display().to_string())),
        ]),
        &mut |ev| {
            let p = ev.get("progress").expect("a progress event");
            events.push((
                p.get_text("phase").unwrap().to_owned(),
                p.get_int("done"),
                p.get_int("total"),
            ));
        },
    )
    .unwrap_or_else(|r| panic!("project.export: {r:?}"));
    (answer, events)
}

/// The contract every export's events keep: a `total` on every event, never
/// below `done`; the first `export` event has one; the last event is
/// `finalize` with `done == total == size`. Returns the first `export`
/// event's `total`.
fn check_events(events: &[(String, Option<i64>, Option<i64>)], size: i64) -> i64 {
    assert_eq!(events.first().map(|e| e.0.as_str()), Some("prepare"));
    for (phase, done, total) in events {
        let total = total.unwrap_or_else(|| panic!("{phase} has no total: {events:?}"));
        assert!(total >= done.unwrap_or(0), "total below done: {events:?}");
    }
    let first = events
        .iter()
        .find(|e| e.0 == "export")
        .and_then(|e| e.2)
        .unwrap_or_else(|| panic!("no export event: {events:?}"));
    let last = events.last().unwrap();
    assert_eq!(last.0, "finalize", "{events:?}");
    assert_eq!((last.1, last.2), (Some(size), Some(size)), "{events:?}");
    first
}

fn logical(home: &Path) -> i64 {
    call(
        home,
        "project.stats",
        &[("project", t("shop/app")), ("detail", SdkValue::Bool(true))],
    )
    .get_int("size")
    .expect("project.stats size")
}

fn noise(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_mul(131) % 251) as u8)
        .collect()
}

#[test]
fn a_plain_tree_s_total_is_exact_from_the_first_event() {
    let home = private_home("plain-home");
    let source = tempdir("plain-src");
    std::fs::create_dir(source.join("dir")).unwrap();
    std::fs::write(source.join("a.txt"), b"alpha\n").unwrap();
    std::fs::write(source.join("dir/big.bin"), noise(3 << 20)).unwrap();
    std::os::unix::fs::symlink("a.txt", source.join("link")).unwrap();
    init(&home, &source);
    let out = tempdir("plain-out");
    let dest = out.join("exported");
    let (answer, events) = export(&home, &dest);
    let size = answer.get_int("size").unwrap();
    assert_eq!(size, 6 + (3 << 20));
    assert_eq!(check_events(&events, size), size);
    for (phase, _, total) in &events {
        assert_eq!(*total, Some(size), "{phase}: {events:?}");
    }
    for d in [home, source, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A hard link writes its bytes once per path. The estimate is the node's
/// recorded logical bytes, the value `project.stats` reports; `total` is
/// never below `done` and is exact at `finalize`.
#[test]
fn a_hard_link_s_total_never_falls_below_done() {
    let home = private_home("link-home");
    let source = tempdir("link-src");
    std::fs::write(source.join("file"), noise(1 << 20)).unwrap();
    std::fs::hard_link(source.join("file"), source.join("alias")).unwrap();
    std::fs::write(source.join("other"), b"other\n").unwrap();
    init(&home, &source);
    let recorded = logical(&home);
    let out = tempdir("link-out");
    let dest = out.join("exported");
    let (answer, events) = export(&home, &dest);
    let size = answer.get_int("size").unwrap();
    assert_eq!(size, (2 << 20) + 6, "each path's bytes are written");
    assert_eq!(check_events(&events, size), recorded.max(0));
    assert_eq!(std::fs::read(dest.join("alias")).unwrap(), noise(1 << 20));
    for d in [home, source, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A hidden path is skipped: the export ends below the estimate, and
/// `finalize` brings `total` down to the bytes written.
#[test]
fn a_hidden_path_ends_the_export_below_its_estimate() {
    let home = private_home("hide-home");
    let source = tempdir("hide-src");
    std::fs::write(source.join("a.txt"), noise(64 << 10)).unwrap();
    std::fs::write(source.join("b.txt"), b"b\n").unwrap();
    init(&home, &source);
    let before = logical(&home);
    layerfs_store::admin::open::service::with_service(
        &layerfs_store::admin::open::args::OpenArgs {
            home: Some(home.clone()),
            store: Some("shop".to_owned()),
            store_path: Some(paths::store_file(&home, "shop").display().to_string()),
            ..Default::default()
        },
        |service| {
            let call = layerfs_protocol::sdk::SdkCall {
                method: "project.hide_path".to_owned(),
                args: SdkValue::map([("project", t("app")), ("path", t("/a.txt"))]),
            };
            layerfs_store_service::methods::call(service, &call)
        },
    )
    .unwrap();
    let out = tempdir("hide-out");
    let dest = out.join("exported");
    let (answer, events) = export(&home, &dest);
    let size = answer.get_int("size").unwrap();
    assert_eq!(size, 2);
    assert!(!dest.join("a.txt").exists());
    let first = check_events(&events, size);
    assert_eq!(before, (64 << 10) + 2);
    assert_eq!(first, before, "the estimate counts the hidden file");
    for d in [home, source, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

fn move_store_file(from: &Path, to: &Path, store: &str) {
    let source = paths::store_dir(from, store);
    let target = paths::store_dir(to, store);
    home::private_dir(&target).unwrap();
    for entry in std::fs::read_dir(&source).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("store.sqlite") {
            std::fs::rename(entry.path(), target.join(&name)).unwrap();
        }
    }
}

fn place_on_box(home: &Path, store: &str) {
    write_record(
        &paths::machine_record(home, "box"),
        &SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-box")),
        ]),
    )
    .unwrap();
    let record_path = paths::store_record(home, store);
    let record = read_record(&record_path).unwrap().unwrap();
    let record = home::with_field(record, "machine", t("box"));
    write_record(&record_path, &record).unwrap();
}

/// The worker sends the estimate in its `prepare` event and the caller's
/// writer carries it: the same events as in this process.
#[test]
fn a_worker_sends_the_total_to_the_caller_s_writer() {
    let home = private_home("wk-home");
    let root = tempdir("wk-guest");
    let source = tempdir("wk-src");
    std::fs::write(source.join("a.txt"), b"alpha\n").unwrap();
    std::fs::write(source.join("big.bin"), noise(3 << 20)).unwrap();
    init(&home, &source);
    layerfs_api::close_idle(std::time::Duration::ZERO);
    move_store_file(&home, &root, "shop");
    place_on_box(&home, "shop");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let guest_root = root.clone();
    std::thread::spawn(move || worker::serve(listener, "k".to_owned(), guest_root));
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&address)), ("secret", t("k"))]),
    )
    .unwrap();
    let out = tempdir("wk-out");
    let dest = out.join("exported");
    let (answer, events) = export(&home, &dest);
    let size = answer.get_int("size").unwrap();
    assert_eq!(size, 6 + (3 << 20));
    assert_eq!(check_events(&events, size), size);
    for (phase, _, total) in &events {
        assert_eq!(*total, Some(size), "{phase}: {events:?}");
    }
    for d in [home, root, source, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// A stand-in worker whose estimate is below the bytes it streams (as a
/// hard link makes it): `total` follows `done` up and `finalize` is exact.
#[test]
fn a_worker_estimate_below_the_bytes_written_is_raised_to_done() {
    let home = private_home("est-home");
    call(&home, "store.create", &[("name", t("shop"))]);
    place_on_box(&home, "shop");
    write_record(
        &paths::project_record(&home, "shop", "app"),
        &SdkValue::map([("name", t("app"))]),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let stand_in = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = worker::read_frame_within(&mut stream, worker::MAX_HELLO).unwrap();
        worker::write_frame(&mut stream, &worker::Hello::own().to_frame()).unwrap();
        let _ = worker::read_frame(&mut stream).unwrap();
        let event = |value: SdkValue| SdkValue::map([("event", value)]);
        worker::write_frame(
            &mut stream,
            &event(SdkValue::map([
                ("phase", t("prepare")),
                ("total", SdkValue::Int(4)),
            ])),
        )
        .unwrap();
        let mut part = Vec::new();
        for name in [&b"one.txt"[..], b"two.txt"] {
            part.push(b'W');
            part.extend_from_slice(&(name.len() as u32).to_be_bytes());
            part.extend_from_slice(name);
            part.extend_from_slice(&0u64.to_be_bytes());
            part.extend_from_slice(&6u32.to_be_bytes());
            part.extend_from_slice(b"hello\n");
        }
        worker::write_frame(
            &mut stream,
            &event(SdkValue::map([("part", SdkValue::Bytes(part))])),
        )
        .unwrap();
        worker::write_frame(
            &mut stream,
            &SdkValue::map([(
                "value",
                SdkValue::map([
                    ("snapshot", t("main@000000000000")),
                    ("node", t(&"01".repeat(33))),
                    ("root", t(&"02".repeat(32))),
                    ("build_times", SdkValue::Bool(false)),
                    ("files", SdkValue::Int(2)),
                    ("directories", SdkValue::Int(0)),
                    ("symlinks", SdkValue::Int(0)),
                    ("bytes", SdkValue::Int(12)),
                ]),
            )]),
        )
        .unwrap();
    });
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&address)), ("secret", t("k"))]),
    )
    .unwrap();
    let out = tempdir("est-out");
    let dest = out.join("exported");
    let (answer, events) = export(&home, &dest);
    stand_in.join().unwrap();
    assert_eq!(answer.get_int("size"), Some(12));
    assert_eq!(check_events(&events, 12), 4, "{events:?}");
    assert_eq!(std::fs::read(dest.join("two.txt")).unwrap(), b"hello\n");
    for d in [home, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}
