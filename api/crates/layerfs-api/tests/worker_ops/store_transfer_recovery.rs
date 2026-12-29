//! What a transfer recovers from (#13 P6, #9): `store remove` deletes the
//! partial copy a certain `store move` to a machine left on its target,
//! whether the dead move's intent or, after a certain failure dropped it,
//! the record's `incoming_on` names that machine; and a `store move` to
//! `native` asks a machine's worker once for each piece: a lost answer is
//! the call's outcome, never asked again.
use layerfs_home::disk::{paths, private_dir, write_entity, write_record};
use layerfs_home::names::StoreName;
use layerfs_home::reply::events::Events;
use layerfs_machine::route::{read_frame, read_frame_within, write_frame, Hello, MAX_HELLO};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
use layerfs_store::backend::sqlite::{create, move_phases, remove};
use layerfs_store::Related;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

static NEXT: AtomicU32 = AtomicU32::new(0);

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn new_dir(tag: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("layerfs-recovery-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The `InUse` checks of a test: nothing holds a Store.
fn idle(_home: &Path, _name: &str) -> Result<(), SdkRefusal> {
    Ok(())
}

fn related() -> Related {
    Related {
        store_idle: idle,
        store_idle_except: None,
        can_remove_project: idle,
    }
}

/// A home with machine `box` (a Lima VM) whose calls the worker at `address`
/// answers.
fn box_machine(home: &Path, address: &str) {
    let machine = SdkValue::map([
        ("name", t("box")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-00000000-box")),
    ]);
    write_entity(&paths::machine_record(home, "box"), &machine).unwrap();
    let worker = SdkValue::map([("address", t(address)), ("secret", t("k"))]);
    write_record(&paths::worker_record(home, "box"), &worker).unwrap();
}

/// A new home and worker root, with a worker serving `box`'s calls on the
/// root in this process.
fn home_with_box(tag: &str) -> (PathBuf, PathBuf) {
    let home = new_dir(tag);
    layerfs_home::disk::open(&home).unwrap();
    let root = new_dir(&format!("{tag}-root"));
    private_dir(&root).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let guest = root.clone();
    std::thread::spawn(move || layerfs_api::worker::serve::serve(listener, "k".to_owned(), guest));
    box_machine(&home, &address);
    (home, root)
}

/// A certain `store.move` intent to `box` whose owner (pid 0) is gone.
fn certain_push(phase: &str) -> SdkValue {
    SdkValue::map([
        ("id", t("op-00000000000000bb")),
        ("name", t("store.move")),
        ("phase", t(phase)),
        (
            "args",
            SdkValue::map([
                ("from", t(layerfs_home::names::HOST_MACHINE)),
                ("to", t("box")),
            ]),
        ),
        ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(false)),
    ])
}

/// Store `shop` on native with `fields`, and a partial copy on `box`.
fn shop_with_partial(home: &Path, root: &Path, fields: Vec<(&str, SdkValue)>) -> PathBuf {
    let mut record = StoreRecord::from_record(
        "shop",
        SdkValue::map([
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ]),
    );
    for (field, value) in fields {
        record = record.with(field, value);
    }
    record.write(home).unwrap();
    let remote = paths::store_dir(root, "shop");
    private_dir(&remote).unwrap();
    stage(root, "op-00000000000000bb", b"partial-bytes");
    remote
}

/// A `store.move` whose process died certain at `send` left the target's
/// partial copy, and `store.remove` deletes it with the Store.
#[test]
fn store_remove_deletes_a_dead_pushes_partial_copy() {
    let (home, root) = home_with_box("certain-op");
    let remote = shop_with_partial(&home, &root, vec![("op", certain_push("send"))]);
    let machine = paths::machine_record(&home, "box");

    let name = StoreName::parse("shop").unwrap();
    let removed = remove::remove(&home, &name, related()).unwrap();

    assert_eq!(removed.get_text("outcome"), Some("removed"), "{removed:?}");
    assert_eq!(removed.get_text("store"), Some("shop"), "{removed:?}");
    assert!(
        !paths::store_dir(&home, "shop").exists(),
        "the Store is left"
    );
    assert!(!remote.exists(), "the target keeps a partial copy");
    assert!(machine.is_file(), "the machine was removed with the Store");
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// A legacy incoming_on is not evidence that the file now there belongs to us.
#[test]
fn store_remove_refuses_a_legacy_partial_without_identity() {
    // No worker should be contacted for an unidentified partial copy. Keep
    // the endpoint bound, without racing worker startup against teardown.
    let home = new_dir("certain-record");
    layerfs_home::disk::open(&home).unwrap();
    let root = new_dir("certain-record-root");
    private_dir(&root).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    box_machine(&home, &listener.local_addr().unwrap().to_string());
    let remote = shop_with_partial(&home, &root, vec![("incoming_on", t("box"))]);
    let name = StoreName::parse("shop").unwrap();
    assert_eq!(
        remove::remove(&home, &name, related()).unwrap_err().code,
        "Conflict"
    );
    assert!(paths::store_record(&home, "shop").is_file());
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(
        std::fs::read(remote.join("store.sqlite.incoming")).unwrap(),
        b"partial-bytes"
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

fn stage(root: &Path, id: &str, bytes: &[u8]) {
    let step = StoreStep::Write {
        offset: 0,
        bytes: bytes.to_vec(),
    };
    layerfs_store::backend::sqlite::step_run::run(root, &StepFrame::on("shop", step).placement(id))
        .unwrap();
}

/// A worker on a new port that runs `store.file` steps on `root` and, as the
/// first piece lands, puts a Store file where `install` would rename into:
/// `install` then refuses `Exists` for certain, with `send` and `verify` behind
/// it.
fn steals_the_target(root: &Path, legacy: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let mut stolen = false;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let hello = read_frame_within(&mut stream, MAX_HELLO).ok().flatten();
            if hello.and_then(|h| h.get_text("secret").map(str::to_owned)) != Some("k".to_owned()) {
                continue;
            }
            if write_frame(&mut stream, &Hello::own().to_frame()).is_err() {
                continue;
            }
            let Some(request) = read_frame(&mut stream).ok().flatten() else {
                continue;
            };
            let args = request.get("args").cloned().unwrap_or_default();
            let Some(frame) = StepFrame::decode(&args).ok() else {
                continue;
            };
            let answer = match layerfs_store::backend::sqlite::step_run::run(&root, &frame) {
                Ok(value) => {
                    let value = if legacy && matches!(frame.step, StoreStep::Stat) {
                        SdkValue::map([
                            ("exists", SdkValue::Bool(false)),
                            ("free", SdkValue::Int(i64::MAX)),
                        ])
                    } else {
                        value
                    };
                    // another writer takes the target's name between the check
                    // and the install
                    if !stolen && matches!(frame.step, StoreStep::Write { .. }) {
                        std::fs::write(paths::store_file(&root, "shop"), b"taken").unwrap();
                        stolen = true;
                    }
                    SdkValue::map([("value", value)])
                }
                Err(refusal) => SdkValue::map([(
                    "refused",
                    SdkValue::map([
                        ("code", t(&refusal.code)),
                        ("message", t(&refusal.message)),
                        ("detail", refusal.detail),
                    ]),
                )]),
            };
            let _ = write_frame(&mut stream, &answer);
        }
    });
    address
}

/// A certain failure at `install` keeps the target's partial copy as well as
/// the intent did. The record names the machine, removal preserves the foreign
/// copy, and the Store stays on `native`.
#[test]
fn a_certain_install_failure_keeps_the_target_in_the_record() {
    let home = new_dir("install");
    layerfs_home::disk::open(&home).unwrap();
    let root = new_dir("install-root");
    private_dir(&root).unwrap();
    let address = steals_the_target(&root, false);
    box_machine(&home, &address);
    let name = StoreName::parse("shop").unwrap();
    create::create(&home, &name, None).unwrap();
    let remote = paths::store_dir(&root, "shop");

    let mut sink = |_: SdkValue| {};
    let mut events = Events::new(&mut sink);
    let refused = move_phases::move_to(&home, &mut events, "shop", "box", related()).unwrap_err();

    assert_eq!(refused.code, "Exists", "{}", refused.message);
    assert!(
        refused.message.contains("store move, install:"),
        "{}",
        refused.message
    );
    assert_eq!(refused.detail.get_text("phase"), Some("install"));
    assert!(
        remote.join("store.sqlite.incoming").is_file(),
        "the target keeps the partial copy it wrote"
    );
    let record = StoreRecord::read(&home, "shop").unwrap().unwrap();
    assert_eq!(
        record.machine().unwrap(),
        layerfs_home::names::HOST_MACHINE,
        "the record moved on"
    );
    assert!(record.op().is_none(), "the intent is left");
    let leftovers = layerfs_store::admin::record::settle::leftovers(&record);
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    assert_eq!(
        leftovers[0].kind,
        layerfs_store::admin::record::settle::Kind::Partial
    );
    assert_eq!(leftovers[0].on, "box");

    assert_eq!(
        remove::remove(&home, &name, related()).unwrap_err().code,
        "Conflict"
    );
    assert_eq!(
        std::fs::read(remote.join("store.sqlite")).unwrap(),
        b"taken"
    );
    assert!(remote.join("store.sqlite.incoming").is_file());
    assert!(paths::store_file(&home, "shop").is_file());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// The Store `shop` as it comes to `box`: `store.create` on native, its file
/// moved under the worker's root, the record naming `box`. Answers the bytes
/// the file had.
fn store_on_box(home: &Path, root: &Path) -> Vec<u8> {
    let name = StoreName::parse("shop").unwrap();
    create::create(home, &name, None).unwrap();
    let local = paths::store_file(home, "shop");
    let bytes = std::fs::read(&local).unwrap();
    let remote = paths::store_dir(root, "shop");
    private_dir(&remote).unwrap();
    std::fs::write(remote.join("store.sqlite"), &bytes).unwrap();
    std::fs::remove_file(&local).unwrap();
    let record = StoreRecord::read(home, "shop")
        .unwrap()
        .unwrap()
        .with("machine", t("box"));
    record.write(home).unwrap();
    bytes
}

/// A worker on a new port that runs `store.file` steps on `root` and drops the
/// answer to the first `drops` reads, as a lost connection does; answers how
/// many reads it saw.
fn flaky(root: &Path, drops: u32) -> (String, Arc<AtomicU32>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let reads = Arc::new(AtomicU32::new(0));
    let seen = reads.clone();
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let mut left = drops;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let hello = read_frame_within(&mut stream, MAX_HELLO).ok().flatten();
            if hello.and_then(|h| h.get_text("secret").map(str::to_owned)) != Some("k".to_owned()) {
                continue;
            }
            if write_frame(&mut stream, &Hello::own().to_frame()).is_err() {
                continue;
            }
            let Some(request) = read_frame(&mut stream).ok().flatten() else {
                continue;
            };
            let args = request.get("args").cloned().unwrap_or_default();
            let Some(frame) = StepFrame::decode(&args).ok() else {
                continue;
            };
            if matches!(frame.step, StoreStep::Read { .. }) {
                seen.fetch_add(1, Ordering::Relaxed);
                if left > 0 {
                    // the answer is lost: the connection closes unanswered
                    left -= 1;
                    continue;
                }
            }
            let answer = match layerfs_store::backend::sqlite::step_run::run(&root, &frame) {
                Ok(value) => SdkValue::map([("value", value)]),
                Err(refusal) => SdkValue::map([(
                    "refused",
                    SdkValue::map([
                        ("code", t(&refusal.code)),
                        ("message", t(&refusal.message)),
                        ("detail", refusal.detail),
                    ]),
                )]),
            };
            let _ = write_frame(&mut stream, &answer);
        }
    });
    (address, reads)
}

/// A worker that loses a read answer fails the move to `native` at `send` after one
/// attempt, and the uncertain intent stays on the record until the next call settles it: nothing is asked again.
#[test]
fn a_pull_reads_each_piece_once() {
    let home = new_dir("lost");
    layerfs_home::disk::open(&home).unwrap();
    let root = new_dir("lost-root");
    private_dir(&root).unwrap();
    let (address, reads) = flaky(&root, 1);
    box_machine(&home, &address);
    store_on_box(&home, &root);

    let mut sink = |_: SdkValue| {};
    let mut events = Events::new(&mut sink);
    let refused = move_phases::move_to(
        &home,
        &mut events,
        "shop",
        layerfs_home::names::HOST_MACHINE,
        related(),
    )
    .unwrap_err();

    assert_eq!(refused.code, "Unknown", "{}", refused.message);
    assert!(
        refused.message.contains("store move, send:"),
        "{}",
        refused.message
    );
    assert_eq!(refused.detail.get_text("phase"), Some("send"));
    assert_eq!(refused.detail.get_int("retries"), None, "{refused:?}");
    assert_eq!(
        reads.load(Ordering::Relaxed),
        1,
        "the piece was asked again"
    );
    let record = StoreRecord::read(&home, "shop").unwrap().unwrap();
    assert_eq!(record.machine().unwrap(), "box", "the record moved on");
    let op = record.op().expect("the intent is kept");
    assert_eq!(op.name(), "store.move");
    assert_eq!(op.phase(), "send");
    assert!(op.uncertain(), "the piece may have been read");
    assert!(
        !paths::store_file(&home, "shop").exists(),
        "a write ran on native"
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// #225 step 2e: a dead `Stale` pull killed during `send` makes `store.sqlite.incoming`
/// visible in `store.doctor`; completing the pull cleans the host incoming file
/// and recorded move leftovers while preserving top-level unknown fields and
/// non-move / unknown `leftovers` entries (including their extra fields).
#[test]
fn pull_recovery_clears_move_leftovers_and_preserves_unknown_record_fields() {
    let (home, root) = home_with_box("pull-leftover");
    store_on_box(&home, &root);

    let incoming = paths::store_file(&home, "shop").with_file_name("store.sqlite.incoming");
    private_dir(incoming.parent().unwrap()).unwrap();
    stage(&home, "op-pull-dead", b"half-sent-pull");

    let host = layerfs_home::names::HOST_MACHINE;
    let dead_pull = SdkValue::map([
        ("id", t("op-pull-dead")),
        ("name", t("store.move")),
        ("phase", t("send")),
        ("args", SdkValue::map([("from", t("box")), ("to", t(host))])),
        ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(false)),
    ]);
    let record = StoreRecord::read(&home, "shop")
        .unwrap()
        .unwrap()
        .with("op", dead_pull)
        .with(
            "future_field",
            SdkValue::map([("keep", SdkValue::Bool(true))]),
        )
        .with(
            "leftovers",
            SdkValue::List(vec![
                SdkValue::map([
                    ("kind", t("partial")),
                    ("on", t(host)),
                    ("by", t("op-pull-dead")),
                    ("at", SdkValue::Int(10)),
                ]),
                SdkValue::map([
                    ("kind", t("future_staged")),
                    ("on", t("bucket")),
                    ("by", t("op-future")),
                    ("at", SdkValue::Int(20)),
                    ("extra", t("kept")),
                ]),
            ]),
        );
    record.write(&home).unwrap();

    // Before recovery: `settle::visible` sees both `partial` and `future_staged`.
    let before_visible = layerfs_store::admin::record::settle::visible(&record);
    assert!(
        before_visible
            .iter()
            .any(|v| v.kind == "partial" && v.on == host),
        "{before_visible:?}"
    );
    assert!(
        before_visible
            .iter()
            .any(|v| v.kind == "future_staged" && v.on == "bucket"),
        "{before_visible:?}"
    );

    // Executing `store.move` to `host` cleans `partial` + `store.sqlite.incoming`, retires `box`,
    // and preserves `future_field` and `future_staged` (with its extra field).
    let mut move_sink = |_: SdkValue| {};
    let mut move_events = Events::new(&mut move_sink);
    move_phases::move_to(&home, &mut move_events, "shop", host, related()).unwrap();

    assert!(
        !incoming.exists(),
        "partial incoming must be deleted by move"
    );
    let after_record = StoreRecord::read(&home, "shop").unwrap().unwrap();
    assert_eq!(after_record.machine().unwrap(), host);
    assert_eq!(
        after_record
            .field("future_field")
            .and_then(|v| v.get("keep")),
        Some(&SdkValue::Bool(true))
    );
    let kept_leftovers = after_record.leftovers();
    assert_eq!(kept_leftovers.len(), 1, "{kept_leftovers:?}");
    assert_eq!(kept_leftovers[0].kind, "future_staged");
    assert_eq!(
        after_record.field("leftovers").and_then(|v| match v {
            SdkValue::List(items) => items.first().and_then(|i| i.get_text("extra")),
            _ => None,
        }),
        Some("kept")
    );

    // Removing the synthetic `future_staged` entry leaves no recorded leftovers.
    after_record.without("leftovers").write(&home).unwrap();
    let clean_record = StoreRecord::read(&home, "shop").unwrap().unwrap();
    assert!(
        layerfs_store::admin::record::settle::visible(&clean_record).is_empty(),
        "{:?}",
        layerfs_store::admin::record::settle::visible(&clean_record)
    );

    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_missing_stat_capability_refuses_the_move_before_staging() {
    let home = new_dir("legacy");
    layerfs_home::disk::open(&home).unwrap();
    let root = new_dir("legacy-root");
    private_dir(&root).unwrap();
    box_machine(&home, &steals_the_target(&root, true));
    let name = StoreName::parse("shop").unwrap();
    create::create(&home, &name, None).unwrap();
    let mut sink = |_: SdkValue| {};
    let mut events = Events::new(&mut sink);
    let refused = move_phases::move_to(&home, &mut events, "shop", "box", related()).unwrap_err();
    assert_eq!(refused.code, "Unsupported");
    assert_eq!(refused.detail.get_text("phase"), Some("check"));
    assert!(!paths::store_dir(&root, "shop").exists());
    assert!(paths::store_file(&home, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
