//! PR-6a restart, lost-reply, legacy-marker and scratch-custody cases for
//! SQLite compaction without persisted progress phases.
use super::*;
use crate::artifacts;
use layerfs_history::HistoryError;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const GATE_CHILD_STORE: &str = "LAYERFS_PR6A_RESTART_STORE";
const GATE_CHILD_FAILPOINT: &str = "LAYERFS_PR6A_RESTART_FAILPOINT";
const GATE_CHILD_MODE: &str = "LAYERFS_PR6A_RESTART_MODE";
const GATE_SOCKET: &str = "LAYERFS_COMPACT_CRASH_GATE";
const CHILD_OP: [u8; 16] = [0x44u8; 16];

/// Child entry point re-executed by the real-process lost-reply tests.
/// Returns immediately in an ordinary run of the suite.
#[test]
fn restart_child() {
    let Some(store) = std::env::var_os(GATE_CHILD_STORE) else {
        return;
    };
    let store = PathBuf::from(store);
    let mode = std::env::var(GATE_CHILD_MODE).expect("child mode");
    let gate = std::env::var(GATE_SOCKET).expect("gate socket");
    let handles = reopen(&store);
    if mode == "done" {
        let receipt = handles
            .compact(&request(0x44))
            .expect("child compact completes");
        drop(receipt);
        use std::io::Write;
        let mut stream =
            std::os::unix::net::UnixStream::connect(&gate).expect("child gate connect");
        stream.write_all(b"D").unwrap();
        stream.flush().unwrap();
        // Park until the parent SIGKILLs us: the reply is never written out.
        loop {
            std::thread::park();
        }
    }
    assert_eq!(mode, "failpoint");
    let point = match std::env::var(GATE_CHILD_FAILPOINT).as_deref() {
        Ok("AfterInstall") => CompactFailpoint::AfterInstall,
        Ok("BeforeInstall") => CompactFailpoint::BeforeInstall,
        other => panic!("unknown child failpoint {other:?}"),
    };
    let outcome = handles.compact(&CompactRequest {
        op_id: CHILD_OP,
        owner_pid: Some(std::process::id()),
        failpoint: Some(point),
        ..CompactRequest::default()
    });
    panic!("the parent did not kill the child at {point:?}: {outcome:?}");
}

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn kill(&mut self) -> std::process::ExitStatus {
        let mut child = self.0.take().expect("a running child");
        child.kill().expect("SIGKILL the child");
        child.wait().expect("the killed child is reaped")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn gate_socket(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    PathBuf::from(format!(
        "/tmp/pr6a-rs-{}-{}-{}.sock",
        tag,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Spawns `restart_child` and returns once it sent its one readiness byte.
/// `expected_byte` is `b'R'` (stopped at a failpoint gate) or `b'D'` (done).
fn spawn_child(
    tag: &str,
    store: &Path,
    mode: &str,
    failpoint: &str,
    expected_byte: u8,
) -> (ChildGuard, std::os::unix::net::UnixStream, PathBuf, u32) {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let gate = gate_socket(tag);
    let _ = std::fs::remove_file(&gate);
    let listener = std::os::unix::net::UnixListener::bind(&gate).expect("bind gate socket");
    listener.set_nonblocking(true).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash::restart::restart_child", "--nocapture"])
        .env(GATE_CHILD_STORE, store)
        .env(GATE_CHILD_MODE, mode)
        .env(GATE_CHILD_FAILPOINT, failpoint)
        .env(GATE_SOCKET, &gate)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn restart child");
    let pid = child.id();
    let mut guard = ChildGuard(Some(child));
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = guard.0.as_mut().unwrap().try_wait().unwrap() {
                    panic!("child ended before gate ({status}): {failpoint} {mode}");
                }
                assert!(Instant::now() < deadline, "child never reached gate");
                std::thread::yield_now();
            }
            Err(error) => panic!("gate accept: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let mut ready = [0u8; 1];
    stream.read_exact(&mut ready).expect("child readiness byte");
    assert_eq!(ready[0], expected_byte, "child readiness byte");
    (guard, stream, gate, pid)
}

struct Seed {
    _temp: Temp,
    handles: Option<SqliteHandles>,
    path: PathBuf,
    live: ObjectId,
    live_bytes: Vec<u8>,
    dead: ObjectId,
    stack: layerfs_history::LayerStackRecord,
    before: u64,
}

fn seed_fixture() -> Seed {
    let (temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    let stack = initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack no retained root reaches");
    let live_bytes = object_bytes(&handles, live);
    let before = generation(&handles);
    Seed {
        _temp: temp,
        handles: Some(handles),
        path,
        live,
        live_bytes,
        dead,
        stack,
        before,
    }
}

fn assert_receipt_matches(
    got: &layerfs_persistence::CompactReceipt,
    expected: &layerfs_persistence::CompactReceipt,
) {
    assert_eq!(got.path, expected.path);
    assert_eq!(got.generation_before, expected.generation_before);
    assert_eq!(got.generation_after, expected.generation_after);
    assert_eq!(got.dead_bytes_bound, expected.dead_bytes_bound);
    assert_eq!(got.dead_bytes_refined, expected.dead_bytes_refined);
    assert_eq!(got.logical_discarded, expected.logical_discarded);
    assert_eq!(got.backend_reusable, expected.backend_reusable);
    assert_eq!(got.physical_shrink, expected.physical_shrink);
    assert_eq!(got.kept_waste, expected.kept_waste);
    assert_eq!(got.peak_temp_bytes, expected.peak_temp_bytes);
    assert!(
        got.residue.artifacts.is_empty(),
        "residue: {:?}",
        got.residue
    );
    assert_eq!(got.residue.bytes, 0);
}

fn assert_clean_settled_store(
    store: &Path,
    expected_generation: u64,
    live: ObjectId,
    live_bytes: &[u8],
    dead: ObjectId,
) {
    assert!(compact_op_status(store).is_none(), "no .compact-op left");
    assert!(!artifacts::op_path(store).exists());
    assert!(
        artifacts::rebuild_entries(store).is_empty(),
        "no new scratch left: {:?}",
        artifacts::rebuild_entries(store)
    );
    assert!(!with_suffix(store, ".compact").exists());
    assert!(!with_suffix(store, ".compact-visited").exists());
    assert_eq!(table_rows(store, "kept_node"), 0, "kept_node cleared");
    assert_eq!(table_rows(store, "gc_intent"), 0, "gc_intent cleared");
    let handles = reopen(store);
    assert_eq!(
        generation(&handles),
        expected_generation,
        "exact installed generation"
    );
    assert!(located(&handles, live), "live root located");
    assert_eq!(
        object_bytes(&handles, live).as_slice(),
        live_bytes,
        "live bytes exact"
    );
    assert!(!located(&handles, dead), "dead pack collected once");
    clean(&handles);
    drop(handles);
}

fn raw_intent_phases(store: &Path) -> Vec<Option<String>> {
    let connection =
        rusqlite::Connection::open_with_flags(store, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut stmt = connection
        .prepare("SELECT phase FROM gc_intent WHERE kind = 'compaction'")
        .unwrap();
    let rows = stmt
        .query_map([], |row| row.get::<_, Option<String>>(0))
        .unwrap();
    let mut out = Vec::new();
    for row in rows {
        out.push(row.unwrap());
    }
    out
}

static MARK_SNAPSHOTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn snapshot_marker(store: &Path) {
    let text = std::fs::read_to_string(artifacts::op_path(store)).expect("marker text");
    MARK_SNAPSHOTS.lock().unwrap().push(text);
}

#[test]
fn marker_has_invariant_phase_two_writes_and_null_intent_phase() {
    let seed = seed_fixture();
    MARK_SNAPSHOTS.lock().unwrap().clear();
    let receipt = seed
        .handles
        .unwrap()
        .compact(&CompactRequest {
            op_id: [0x31; 16],
            before_install_hook: Some(snapshot_marker),
            before_settle_hook: Some(snapshot_marker),
            ..CompactRequest::default()
        })
        .unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, seed.before);
    assert_eq!(receipt.generation_after, seed.before + 1);
    let snaps = MARK_SNAPSHOTS.lock().unwrap().clone();
    assert_eq!(snaps.len(), 2, "two snapshots: write 2 and settle window");
    assert_eq!(
        snaps[0], snaps[1],
        "nothing rewrote the marker between write 2 and settle (no cleanup rewrite)"
    );
    assert_eq!(artifacts::op_field(&snaps[0], "phase"), Some("compact"));
    assert_eq!(artifacts::op_field(&snaps[0], "returned"), Some("0"));
    assert_eq!(artifacts::op_field(&snaps[0], "installed"), Some("1"));
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );

    // Before write 2 (stopped during verify), the marker is the admission write:
    // `phase=compact`, `returned` only from `mark_returned`, and no `installed` report.
    let verify_seed = seed_fixture();
    let err = verify_seed
        .handles
        .unwrap()
        .compact(&request_at([0x32; 16], CompactFailpoint::DuringVerify))
        .unwrap_err();
    assert!(matches!(err, HistoryError::UnknownOutcome));
    artifacts::assert_raw_phase_compact(&verify_seed.path);
    let text = artifacts::read_op_text(&verify_seed.path);
    assert_eq!(
        artifacts::op_field(&text, "installed"),
        None,
        "no report before write 2: {text}"
    );
    assert_eq!(artifacts::op_field(&text, "returned"), Some("1"));
    assert_eq!(
        raw_intent_phases(&verify_seed.path),
        vec![None],
        "nullable compaction intent phase stays None"
    );
    let reopened = reopen(&verify_seed.path);
    assert_eq!(generation(&reopened), verify_seed.before);
    drop(reopened);
    let recovered = reopen(&verify_seed.path).compact(&request(0x33)).unwrap();
    assert_eq!(recovered.generation_after, verify_seed.before + 1);
    assert_clean_settled_store(
        &verify_seed.path,
        verify_seed.before + 1,
        verify_seed.live,
        &verify_seed.live_bytes,
        verify_seed.dead,
    );

    // After write 2 (`BeforeInstall`) the report IS on disk, but Store is still at `G`:
    // the next run must rebuild from `G` rather than replay the report at `G`.
    let before_install_seed = seed_fixture();
    let err = before_install_seed
        .handles
        .unwrap()
        .compact(&request_at([0x34; 16], CompactFailpoint::BeforeInstall))
        .unwrap_err();
    assert!(matches!(err, HistoryError::UnknownOutcome));
    artifacts::assert_raw_phase_compact(&before_install_seed.path);
    let text = artifacts::read_op_text(&before_install_seed.path);
    assert_eq!(
        artifacts::op_field(&text, "installed"),
        Some("1"),
        "write 2 persisted report: {text}"
    );
    let reopened = reopen(&before_install_seed.path);
    assert_eq!(
        generation(&reopened),
        before_install_seed.before,
        "still old G before switch"
    );
    let rebuilt = reopened.compact(&request(0x35)).unwrap();
    assert_eq!(rebuilt.path, CompactPath::Rebuild);
    assert_eq!(rebuilt.generation_before, before_install_seed.before);
    assert_eq!(rebuilt.generation_after, before_install_seed.before + 1);
    assert_clean_settled_store(
        &before_install_seed.path,
        before_install_seed.before + 1,
        before_install_seed.live,
        &before_install_seed.live_bytes,
        before_install_seed.dead,
    );
}

#[test]
fn lost_reply_after_durable_install_before_settle_replays_exact_report() {
    // Control receipt from an uninterrupted twin fixture.
    let control = seed_fixture();
    let expected = control.handles.unwrap().compact(&request(0x41)).unwrap();
    assert_eq!(expected.path, CompactPath::Rebuild);
    assert_eq!(expected.generation_before, control.before);
    assert_eq!(expected.generation_after, control.before + 1);

    let seed = seed_fixture();
    drop(seed.handles.unwrap()); // child must own the writable Store alone
    let (mut child, _stream, gate, pid) =
        spawn_child("install", &seed.path, "failpoint", "AfterInstall", b'R');
    let status = child.kill();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(9), "child SIGKILLed: {status:?}");
    let _ = std::fs::remove_file(&gate);

    // Exact post-rename, pre-settle state left by SIGKILL (no Drop ran).
    artifacts::assert_raw_phase_compact(&seed.path);
    let text = artifacts::read_op_text(&seed.path);
    assert_eq!(artifacts::op_field(&text, "installed"), Some("1"));
    assert_eq!(
        artifacts::op_field(&text, "returned"),
        Some("0"),
        "SIGKILL skipped mark_returned"
    );
    let expected_op_hex = artifacts::hex(&CHILD_OP);
    assert_eq!(
        artifacts::op_field(&text, "op_id"),
        Some(expected_op_hex.as_str())
    );
    assert_eq!(
        artifacts::op_field(&text, "owner_pid"),
        Some(pid.to_string().as_str())
    );
    let (targets, visits) = artifacts::scratch_main(&seed.path);
    assert!(
        targets.is_empty(),
        "fresh target already renamed into Store"
    );
    assert_eq!(visits.len(), 1, "visited scratch still awaits settle");

    let reopened = reopen(&seed.path);
    assert_eq!(generation(&reopened), seed.before + 1, "Store is at G+1");
    assert_eq!(
        object_bytes(&reopened, seed.live).as_slice(),
        seed.live_bytes.as_slice()
    );
    assert!(!located(&reopened, seed.dead));
    assert_eq!(
        intents(&reopened).len(),
        1,
        "admission intent lives until settle"
    );

    let recovered = reopened.compact(&request(0x42)).unwrap();
    assert_receipt_matches(&recovered, &expected);
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );

    // A later `store compact` recomputes cleanly with no second bump.
    let again = reopen(&seed.path).compact(&request(0x43)).unwrap();
    assert_eq!(again.path, CompactPath::None);
    assert_eq!(again.generation_before, seed.before + 1);
    assert_eq!(again.generation_after, seed.before + 1);
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );
}

#[test]
fn lost_reply_after_complete_settle_and_unlink_recomputes_cleanly() {
    let seed = seed_fixture();
    drop(seed.handles.unwrap());
    let (mut child, _stream, gate, _pid) = spawn_child("done", &seed.path, "done", "-", b'D');

    // The child already completed `compact` (settle done, marker unlinked) and
    // still runs: the marker was removed before the reply left the engine, and
    // `Returned` did not recreate it.
    assert!(
        !artifacts::op_path(&seed.path).exists(),
        "marker unlinked before reply"
    );
    assert!(compact_op_status(&seed.path).is_none());
    assert!(
        artifacts::rebuild_entries(&seed.path).is_empty(),
        "settle left no scratch"
    );

    use std::os::unix::process::ExitStatusExt;
    let status = child.kill();
    assert_eq!(
        status.signal(),
        Some(9),
        "reply lost after settle via SIGKILL"
    );
    let _ = std::fs::remove_file(&gate);

    let reopened = reopen(&seed.path);
    assert_eq!(generation(&reopened), seed.before + 1);
    assert_eq!(
        object_bytes(&reopened, seed.live).as_slice(),
        seed.live_bytes.as_slice()
    );
    assert!(!located(&reopened, seed.dead));
    assert!(intents(&reopened).is_empty());

    let fresh = reopened.compact(&request(0x45)).unwrap();
    assert_eq!(
        fresh.path,
        CompactPath::None,
        "already collected: fresh decision is none"
    );
    assert_eq!(fresh.generation_before, seed.before + 1);
    assert_eq!(fresh.generation_after, seed.before + 1);
    assert!(fresh.residue.artifacts.is_empty());
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );
}

#[test]
fn repeated_crash_restart_cycles_share_op_id_with_disjoint_nonces() {
    let control = seed_fixture();
    let expected = control.handles.unwrap().compact(&request(0x60)).unwrap();

    let fixture = seed_fixture();
    let op = [0x55u8; 16];
    let op_hex = artifacts::hex(&op);

    // Round 1: DuringCopy.
    let err = fixture
        .handles
        .unwrap()
        .compact(&request_at(op, CompactFailpoint::DuringCopy))
        .unwrap_err();
    assert!(matches!(err, HistoryError::UnknownOutcome));
    artifacts::assert_raw_phase_compact(&fixture.path);
    let round1_main = {
        let (mut t, mut v) = artifacts::scratch_main(&fixture.path);
        t.append(&mut v);
        t
    };
    assert_eq!(
        round1_main.len(),
        2,
        "target and visited exist at DuringCopy"
    );
    let nonce1 = artifacts::nonce_of(&round1_main[0]);
    assert_eq!(nonce1.len(), 32);
    for path in &round1_main {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.contains(&format!("-{op_hex}-")),
            "scratch embeds caller op id: {name}"
        );
    }
    {
        let check = reopen(&fixture.path);
        assert_eq!(generation(&check), fixture.before, "old G after round 1");
        assert_eq!(
            object_bytes(&check, fixture.live).as_slice(),
            fixture.live_bytes.as_slice()
        );
        assert!(located(&check, fixture.dead));
    }

    // Round 2: BeforeInstall, reusing the caller's op ID.
    let err = reopen(&fixture.path)
        .compact(&request_at(op, CompactFailpoint::BeforeInstall))
        .unwrap_err();
    assert!(matches!(err, HistoryError::UnknownOutcome));
    artifacts::assert_raw_phase_compact(&fixture.path);
    for old in &round1_main {
        assert!(
            !old.exists(),
            "round 1 scratch removed by round 2 adoption: {}",
            old.display()
        );
    }
    let round2_main = {
        let (mut t, mut v) = artifacts::scratch_main(&fixture.path);
        t.append(&mut v);
        t
    };
    assert_eq!(round2_main.len(), 2);
    let nonce2 = artifacts::nonce_of(&round2_main[0]);
    assert_ne!(nonce2, nonce1, "disjoint nonces across rounds");
    for path in artifacts::rebuild_entries(&fixture.path) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.contains(&nonce2),
            "only round 2 nonce scratch remains: {name}"
        );
    }
    {
        let check = reopen(&fixture.path);
        assert_eq!(
            generation(&check),
            fixture.before,
            "still old G before rename"
        );
        assert_eq!(
            object_bytes(&check, fixture.live).as_slice(),
            fixture.live_bytes.as_slice()
        );
    }

    // Round 3: AfterInstall, reusing the same op ID again.
    let err = reopen(&fixture.path)
        .compact(&request_at(op, CompactFailpoint::AfterInstall))
        .unwrap_err();
    assert!(matches!(err, HistoryError::UnknownOutcome));
    artifacts::assert_raw_phase_compact(&fixture.path);
    for old in &round2_main {
        assert!(
            !old.exists(),
            "round 2 scratch gone by round 3: {}",
            old.display()
        );
    }
    let (_, visits) = artifacts::scratch_main(&fixture.path);
    assert_eq!(visits.len(), 1);
    let nonce3 = artifacts::nonce_of(&visits[0]);
    assert_ne!(nonce3, nonce1);
    assert_ne!(nonce3, nonce2);
    for path in artifacts::rebuild_entries(&fixture.path) {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.contains(&nonce3));
    }
    {
        let check = reopen(&fixture.path);
        assert_eq!(
            generation(&check),
            fixture.before + 1,
            "single G+1 after switch"
        );
        assert_eq!(
            object_bytes(&check, fixture.live).as_slice(),
            fixture.live_bytes.as_slice()
        );
        assert!(!located(&check, fixture.dead));
        assert_eq!(
            check
                .history
                .layer_stack(fixture.stack.id)
                .unwrap()
                .unwrap()
                .head_layer,
            fixture.stack.head_layer,
            "LayerStack head unchanged across switch"
        );
    }

    let recovered = reopen(&fixture.path).compact(&request(0x56)).unwrap();
    assert_receipt_matches(&recovered, &expected);
    assert_clean_settled_store(
        &fixture.path,
        fixture.before + 1,
        fixture.live,
        &fixture.live_bytes,
        fixture.dead,
    );
}

fn never_live(_: Option<u32>, _: Option<u64>, _: Option<u128>, _: Option<u64>) -> bool {
    false
}

#[test]
fn legacy_v1_markers_keep_six_phases_and_missing_optional_fields() {
    let phases = ["admission", "mark", "build", "verify", "install", "cleanup"];
    for (index, phase) in phases.iter().enumerate() {
        let seed = seed_fixture();
        let op = [u8::try_from(0x20 + index).unwrap(); 16];
        let mut text =
            artifacts::legacy_op_text(op, seed.before as i64, phase, catalog_id().as_slice(), None);
        // Old records can lack `returned` and `owner_pid_namespace`.
        text = artifacts::without_line(&text, "returned");
        text = artifacts::without_line(&text, "owner_pid_namespace");
        std::fs::write(artifacts::op_path(&seed.path), text).unwrap();
        let mj = with_suffix(&seed.path, ".compact-mj0001");
        std::fs::write(&mj, b"legacy super-journal").unwrap();
        let legacy_target = with_suffix(&seed.path, ".compact");
        if index % 2 == 0 {
            std::fs::write(&legacy_target, b"legacy staged").unwrap();
        }

        let status = compact_op_status(&seed.path).expect("legacy marker decodes");
        assert_eq!(
            status.phase, *phase,
            "legacy phase preserved verbatim on CompactOpStatus"
        );
        assert!(!status.returned, "missing returned reads as false");
        assert_eq!(
            status.status(false).phase,
            if *phase == "admission" {
                "mark"
            } else {
                *phase
            },
            "legacy status() phase projection"
        );

        let receipt = seed
            .handles
            .unwrap()
            .compact(&CompactRequest {
                op_id: [0x60 + u8::try_from(index).unwrap(); 16],
                owner_live: Some(never_live),
                ..CompactRequest::default()
            })
            .unwrap();
        assert_eq!(
            receipt.path,
            CompactPath::Rebuild,
            "phase {phase} leftover adopted and rebuilt"
        );
        assert_eq!(receipt.generation_before, seed.before);
        assert_eq!(receipt.generation_after, seed.before + 1);
        assert!(!mj.exists(), ".compact-mj0001 removed by legacy settlement");
        assert!(
            !legacy_target.exists(),
            "legacy .compact removed by legacy settlement"
        );
        assert!(!artifacts::op_path(&seed.path).exists());
        assert_clean_settled_store(
            &seed.path,
            seed.before + 1,
            seed.live,
            &seed.live_bytes,
            seed.dead,
        );
    }

    // A legacy live-owner record (no `returned`, no namespace) refuses a second
    // run with `BusyOp` carrying its verbatim legacy phase, and touches nothing.
    let seed = seed_fixture();
    let mut text = artifacts::legacy_op_text(
        [0x77; 16],
        seed.before as i64,
        "verify",
        catalog_id().as_slice(),
        Some(std::process::id()),
    );
    text = artifacts::without_line(&text, "returned");
    text = artifacts::without_line(&text, "owner_pid_namespace");
    std::fs::write(artifacts::op_path(&seed.path), &text).unwrap();
    let legacy_target = with_suffix(&seed.path, ".compact");
    std::fs::write(&legacy_target, b"live owner legacy target").unwrap();

    fn owner_without_namespace(
        pid: Option<u32>,
        start: Option<u64>,
        boot: Option<u128>,
        ns: Option<u64>,
    ) -> bool {
        pid == Some(std::process::id()) && start.is_none() && boot.is_none() && ns.is_none()
    }
    let err = seed
        .handles
        .unwrap()
        .compact(&CompactRequest {
            op_id: [0x78; 16],
            owner_live: Some(owner_without_namespace),
            ..CompactRequest::default()
        })
        .unwrap_err();
    match err {
        HistoryError::BusyOp(state) => {
            assert_eq!(
                state.phase.as_deref(),
                Some("verify"),
                "legacy BusyOp phase verbatim"
            );
        }
        other => panic!("expected BusyOp, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(artifacts::op_path(&seed.path)).unwrap(),
        text
    );
    assert_eq!(
        std::fs::read(&legacy_target).unwrap(),
        b"live owner legacy target"
    );
}

#[test]
fn legacy_markers_at_g_and_g_plus_one_replay_only_at_successor() {
    // Part A: Store still at `G`, even with an `installed` report on disk -> never replay at `G`.
    let seed = seed_fixture();
    let base = artifacts::legacy_op_text(
        [0x81; 16],
        seed.before as i64,
        "compact",
        catalog_id().as_slice(),
        None,
    );
    let text = artifacts::append_installed(&base, 123_457, 23_456, 8_192, 65_536, 4_096, 987_654);
    std::fs::write(artifacts::op_path(&seed.path), text).unwrap();
    let receipt = seed.handles.unwrap().compact(&request(0x82)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, seed.before);
    assert_eq!(receipt.generation_after, seed.before + 1);
    assert_ne!(
        receipt.dead_bytes_bound, 123_457,
        "report from G marker must never replay at G"
    );
    assert!(receipt.dead_bytes_bound > 0);
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );

    // Part B: Store really installed at `G+1` + legacy marker at `G` with report -> exact replay.
    let seed = seed_fixture();
    let first = seed.handles.unwrap().compact(&request(0x83)).unwrap();
    assert_eq!(first.generation_after, seed.before + 1);
    let mut text = artifacts::legacy_op_text(
        [0x84; 16],
        seed.before as i64,
        "cleanup",
        catalog_id().as_slice(),
        None,
    );
    text = artifacts::without_line(&text, "returned");
    text = artifacts::append_installed(&text, 123_457, 23_456, 8_192, 65_536, 4_096, 987_654);
    let ref_one = artifacts::hex(&[0xabu8; 32]);
    let ref_two = artifacts::hex(&[0xcdu8; 32]);
    text = text.replace("installed_kept_capped=0", "installed_kept_capped=1");
    text = text.replace(
        "installed_kept_refs=\n",
        &format!("installed_kept_refs={ref_one},{ref_two}\n"),
    );
    std::fs::write(artifacts::op_path(&seed.path), &text).unwrap();

    let replayed = reopen(&seed.path).compact(&request(0x85)).unwrap();
    assert_eq!(replayed.path, CompactPath::Rebuild);
    assert_eq!(replayed.generation_before, seed.before);
    assert_eq!(replayed.generation_after, seed.before + 1);
    assert_eq!(replayed.dead_bytes_bound, 123_457);
    assert_eq!(replayed.dead_bytes_refined, 123_457);
    assert_eq!(replayed.logical_discarded, 23_456);
    assert_eq!(replayed.backend_reusable, 8_192);
    assert_eq!(replayed.physical_shrink, 65_536);
    assert_eq!(replayed.peak_temp_bytes, 4_096);
    assert_eq!(
        replayed.kept_waste.delta_base_references,
        vec![[0xabu8; 32], [0xcdu8; 32]]
    );
    assert!(replayed.kept_waste.delta_base_references_capped);
    assert!(replayed.residue.artifacts.is_empty());
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );

    // Part C: Store at `G+1` + legacy marker at `G` WITHOUT report -> settles and
    // re-decides on the installed Store without inventing totals or a new bump.
    let text = {
        let mut t = artifacts::legacy_op_text(
            [0x86; 16],
            seed.before as i64,
            "install",
            catalog_id().as_slice(),
            None,
        );
        t = artifacts::without_line(&t, "returned");
        t
    };
    std::fs::write(artifacts::op_path(&seed.path), text).unwrap();
    let fallback = reopen(&seed.path).compact(&request(0x87)).unwrap();
    assert_eq!(
        fallback.path,
        CompactPath::None,
        "installed Store re-decides cleanly, not report replay"
    );
    assert_eq!(fallback.generation_before, seed.before + 1);
    assert_eq!(fallback.generation_after, seed.before + 1);
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );
}

#[test]
fn future_generation_malformed_and_unrecorded_strays_stay_untouched() {
    let seed = seed_fixture();
    let cat_hex = artifacts::hex(catalog_id().as_slice());

    // Future-generation record: neither the marker nor new scratch it sits beside is touched.
    let marker_op = [0x91u8; 16];
    let text = artifacts::legacy_op_text(
        marker_op,
        (seed.before + 5) as i64,
        "compact",
        catalog_id().as_slice(),
        None,
    );
    std::fs::write(artifacts::op_path(&seed.path), &text).unwrap();
    let future_scratch = artifacts::scratch_name(
        &seed.path,
        &cat_hex,
        &artifacts::hex(&marker_op),
        &"ab".repeat(16),
        "db",
    );
    std::fs::write(&future_scratch, b"future run scratch").unwrap();
    let err = seed.handles.unwrap().compact(&request(0x92)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "future generation: {err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(artifacts::op_path(&seed.path)).unwrap(),
        text
    );
    assert_eq!(
        std::fs::read(&future_scratch).unwrap(),
        b"future run scratch"
    );
    std::fs::remove_file(artifacts::op_path(&seed.path)).unwrap();
    std::fs::remove_file(&future_scratch).unwrap();

    // Malformed markers: left byte-identical, and new scratch beside them is untouched.
    let good = artifacts::legacy_op_text(
        marker_op,
        seed.before as i64,
        "mark",
        catalog_id().as_slice(),
        None,
    );
    let bad_texts = vec![
        "not a key value record\n".to_owned(),
        good.replace("version=1", "version=9"),
        artifacts::without_line(&good, "generation"),
    ];
    for bad in bad_texts {
        std::fs::write(artifacts::op_path(&seed.path), &bad).unwrap();
        let scratch = artifacts::scratch_name(
            &seed.path,
            &cat_hex,
            &"12".repeat(16),
            &"cd".repeat(16),
            "db",
        );
        std::fs::write(&scratch, b"scratch beside malformed").unwrap();
        let err = reopen(&seed.path).compact(&request(0x93)).unwrap_err();
        assert!(
            matches!(err, HistoryError::Integrity(_)),
            "malformed marker: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(artifacts::op_path(&seed.path)).unwrap(),
            bad
        );
        assert_eq!(
            std::fs::read(&scratch).unwrap(),
            b"scratch beside malformed"
        );
        std::fs::remove_file(artifacts::op_path(&seed.path)).unwrap();
        std::fs::remove_file(&scratch).unwrap();
    }

    // Unrecorded legacy `.compact-mj0001` stray: exact Exists, nothing deleted or written.
    let mj = with_suffix(&seed.path, ".compact-mj0001");
    std::fs::write(&mj, b"unrecorded super-journal").unwrap();
    let orphan = artifacts::scratch_name(
        &seed.path,
        &cat_hex,
        &"13".repeat(16),
        &"ef".repeat(16),
        "db",
    );
    std::fs::write(&orphan, b"orphan new scratch").unwrap();
    let err = reopen(&seed.path).compact(&request(0x94)).unwrap_err();
    match err {
        HistoryError::Exists(text) => assert_eq!(text, "unrecorded compaction artifact"),
        other => panic!("expected Exists for unrecorded .compact-mj0001, got {other:?}"),
    }
    assert_eq!(std::fs::read(&mj).unwrap(), b"unrecorded super-journal");
    assert_eq!(std::fs::read(&orphan).unwrap(), b"orphan new scratch");
    assert!(
        !artifacts::op_path(&seed.path).exists(),
        "no marker written on Exists refusal"
    );

    // Once the unrecorded legacy stray is gone, orphan new scratch of this catalog is reclaimed.
    std::fs::remove_file(&mj).unwrap();
    let receipt = reopen(&seed.path).compact(&request(0x95)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert!(
        !orphan.exists(),
        "orphan new scratch reclaimed once legacy stray removed"
    );
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );
}

#[test]
fn symlinks_directories_and_collisions_refuse_without_deleting() {
    use std::os::unix::fs::symlink;
    let seed = seed_fixture();
    let cat_hex = artifacts::hex(catalog_id().as_slice());
    let victim = seed.path.with_file_name("victim-sentinel");
    // Even valid marker text behind the symlink must never be opened through it.
    let victim_bytes = artifacts::legacy_op_text(
        [0x99; 16],
        seed.before as i64,
        "build",
        catalog_id().as_slice(),
        None,
    );
    std::fs::write(&victim, &victim_bytes).unwrap();

    // 1. Symlink at `.compact-op`.
    symlink(&victim, artifacts::op_path(&seed.path)).unwrap();
    let err = seed.handles.unwrap().compact(&request(0x96)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "symlink marker: {err:?}"
    );
    assert!(std::fs::symlink_metadata(artifacts::op_path(&seed.path))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);
    std::fs::remove_file(artifacts::op_path(&seed.path)).unwrap();

    // 1b. Non-regular `.compact-op.tmp` (symlink or directory) with no marker refuses
    // `Integrity` in settlement and is never followed, deleted or overwritten.
    let tmp_link = artifacts::with_suffix(&seed.path, ".compact-op.tmp");
    symlink(&victim, &tmp_link).unwrap();
    let err = reopen(&seed.path).compact(&request(0x9d)).unwrap_err();
    assert!(
        matches!(
            err,
            HistoryError::Integrity("compaction temporary record is not a regular file")
        ),
        ".compact-op.tmp symlink no marker: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&tmp_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);
    assert!(!artifacts::op_path(&seed.path).exists());
    std::fs::remove_file(&tmp_link).unwrap();

    let tmp_dir = artifacts::with_suffix(&seed.path, ".compact-op.tmp");
    std::fs::create_dir(&tmp_dir).unwrap();
    std::fs::write(tmp_dir.join("inner"), b"tmp dir inner sentinel").unwrap();
    let err = reopen(&seed.path).compact(&request(0x9e)).unwrap_err();
    assert!(
        matches!(
            err,
            HistoryError::Integrity("compaction temporary record is not a regular file")
        ),
        ".compact-op.tmp directory no marker: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&tmp_dir)
        .unwrap()
        .file_type()
        .is_dir());
    assert_eq!(
        std::fs::read(tmp_dir.join("inner")).unwrap(),
        b"tmp dir inner sentinel"
    );
    assert!(!artifacts::op_path(&seed.path).exists());
    std::fs::remove_dir_all(&tmp_dir).unwrap();
    assert_eq!(generation(&reopen(&seed.path)), seed.before);

    // 2. Symlink at a matching new-scratch `.db` name with no marker.
    let link_scratch = artifacts::scratch_name(
        &seed.path,
        &cat_hex,
        &"21".repeat(16),
        &"22".repeat(16),
        "db",
    );
    symlink(&victim, &link_scratch).unwrap();
    let err = reopen(&seed.path).compact(&request(0x97)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "symlink scratch: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&link_scratch)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);
    assert!(!artifacts::op_path(&seed.path).exists());
    std::fs::remove_file(&link_scratch).unwrap();

    // 3. Directory at a matching new-scratch `.db` name with no marker.
    let dir_scratch = artifacts::scratch_name(
        &seed.path,
        &cat_hex,
        &"23".repeat(16),
        &"24".repeat(16),
        "db",
    );
    std::fs::create_dir(&dir_scratch).unwrap();
    let err = reopen(&seed.path).compact(&request(0x98)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "dir scratch: {err:?}"
    );
    assert!(dir_scratch.is_dir(), "directory never deleted");
    assert!(!artifacts::op_path(&seed.path).exists());
    std::fs::remove_dir(&dir_scratch).unwrap();

    // 4. Recorded leftover + nonregular new scratch -> refused in residue settlement, all kept.
    let marker_text = artifacts::legacy_op_text(
        [0x9a; 16],
        seed.before as i64,
        "compact",
        catalog_id().as_slice(),
        None,
    );
    std::fs::write(artifacts::op_path(&seed.path), marker_text).unwrap();
    let rec_link = artifacts::scratch_name(
        &seed.path,
        &cat_hex,
        &"25".repeat(16),
        &"26".repeat(16),
        "visited",
    );
    symlink(&victim, &rec_link).unwrap();
    let err = reopen(&seed.path).compact(&request(0x9b)).unwrap_err();
    assert!(
        matches!(err, HistoryError::Integrity(_)),
        "recorded nonregular scratch: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&rec_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);
    assert!(
        artifacts::op_path(&seed.path).exists(),
        "breadcrumb kept for nonregular residue"
    );
    std::fs::remove_file(&rec_link).unwrap();
    let settled = reopen(&seed.path).compact(&request(0x9c)).unwrap();
    assert_eq!(settled.path, CompactPath::Rebuild);

    // 5. Public `mark_with_scratch` collision and symlink: never deletes preexisting entries,
    // and the session stays usable afterwards.
    let handles = reopen(&seed.path);
    let existing = seed.path.with_file_name("existing-visited");
    std::fs::write(&existing, b"preexisting visited sentinel").unwrap();
    let err = handles.history.mark_with_scratch(&existing).unwrap_err();
    assert!(
        matches!(err, HistoryError::Exists(_)),
        "existing scratch path: {err:?}"
    );
    assert_eq!(
        std::fs::read(&existing).unwrap(),
        b"preexisting visited sentinel"
    );

    let link_target = seed.path.with_file_name("scratch-link-target");
    std::fs::write(&link_target, b"symlink target sentinel").unwrap();
    let link_scratch2 = seed.path.with_file_name("scratch-link");
    symlink(&link_target, &link_scratch2).unwrap();
    let err = handles
        .history
        .mark_with_scratch(&link_scratch2)
        .unwrap_err();
    assert!(
        matches!(err, HistoryError::Exists(_)),
        "symlink scratch path: {err:?}"
    );
    assert!(std::fs::symlink_metadata(&link_scratch2)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read(&link_target).unwrap(),
        b"symlink target sentinel"
    );
    handles.history.mark().unwrap();
    drop(handles);

    assert_eq!(generation(&reopen(&seed.path)), seed.before + 1);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_bytes);

    // 6. A `.compact-op.tmp` symlink planted after write 2 (before the rename) makes
    // `mark_returned`'s `RunOp::write` refuse `Integrity` rather than write through it:
    // the target is not truncated and the symlink itself is neither followed nor removed.
    fn plant_tmp_symlink(store: &Path) {
        std::os::unix::fs::symlink(
            store.with_file_name("victim-after-write2"),
            artifacts::with_suffix(store, ".compact-op.tmp"),
        )
        .unwrap();
    }
    let seed6 = seed_fixture();
    let victim_after = seed6.path.with_file_name("victim-after-write2");
    std::fs::write(&victim_after, b"post-write2 victim sentinel").unwrap();
    let err = seed6
        .handles
        .unwrap()
        .compact(&CompactRequest {
            op_id: [0x9f; 16],
            failpoint: Some(CompactFailpoint::BeforeInstall),
            before_install_hook: Some(plant_tmp_symlink),
            ..CompactRequest::default()
        })
        .unwrap_err();
    assert!(matches!(err, HistoryError::UnknownOutcome), "{err:?}");
    let planted_tmp = artifacts::with_suffix(&seed6.path, ".compact-op.tmp");
    assert!(std::fs::symlink_metadata(&planted_tmp)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read(&victim_after).unwrap(),
        b"post-write2 victim sentinel"
    );
    let after_text = artifacts::read_op_text(&seed6.path);
    assert_eq!(
        artifacts::op_field(&after_text, "returned"),
        Some("0"),
        "mark_returned refused rather than writing over symlink target"
    );
    assert_eq!(
        artifacts::op_field(&after_text, "installed"),
        Some("1"),
        "write 2 had persisted report before hook"
    );
    assert!(std::fs::symlink_metadata(artifacts::op_path(&seed6.path))
        .unwrap()
        .file_type()
        .is_file());
    std::fs::remove_file(&planted_tmp).unwrap();
    let settled = reopen(&seed6.path).compact(&request(0xa0)).unwrap();
    assert_eq!(settled.path, CompactPath::Rebuild);
    assert_eq!(generation(&reopen(&seed6.path)), seed6.before + 1);
}

#[test]
fn foreign_and_malformed_scratch_names_untouched_while_own_orphans_reclaimed() {
    let seed = seed_fixture();
    let cat_hex = artifacts::hex(catalog_id().as_slice());
    let first = if cat_hex.starts_with('0') { '1' } else { '0' };
    let other_cat = format!("{first}{}", &cat_hex[1..]);
    assert_ne!(other_cat, cat_hex);
    let op_a = "11".repeat(16);
    let op_b = "22".repeat(16);
    let nonce_a = "aa".repeat(16);
    let nonce_b = "bb".repeat(16);

    // Own-catalog orphans (including a sidecar whose `.db` is already gone): all reclaimed.
    let own_db = artifacts::scratch_name(&seed.path, &cat_hex, &op_a, &nonce_a, "db");
    let own_visited = artifacts::scratch_name(&seed.path, &cat_hex, &op_a, &nonce_a, "visited");
    let own_journal_only = with_suffix(
        &artifacts::scratch_name(&seed.path, &cat_hex, &op_b, &nonce_b, "db"),
        "-journal",
    );
    for path in [&own_db, &own_visited, &own_journal_only] {
        std::fs::write(path, b"own orphan").unwrap();
    }

    // Foreign catalog, wrong case and malformed names: never reclaimed, never touched.
    let mut keep = Vec::new();
    let mut plant = |path: PathBuf| {
        std::fs::write(&path, b"do not touch").unwrap();
        keep.push(path);
    };
    plant(artifacts::scratch_name(
        &seed.path, &other_cat, &op_a, &nonce_a, "db",
    ));
    plant(artifacts::scratch_name(
        &seed.path, &other_cat, &op_a, &nonce_a, "visited",
    ));
    plant(with_suffix(
        &seed.path,
        &format!(".lfs-rebuild-{cat_hex}-{}-{nonce_a}.db", "AB".repeat(16)),
    ));
    plant(artifacts::scratch_name(
        &seed.path, &cat_hex, "abcd", &nonce_a, "db",
    ));
    plant(with_suffix(
        &seed.path,
        &format!(".lfs-rebuild-{cat_hex}-{op_a}-{nonce_a}.tmp"),
    ));
    plant(with_suffix(
        &seed.path,
        &format!(".lfs-rebuild-{cat_hex}-{op_a}-{nonce_a}.db.bak"),
    ));
    plant(with_suffix(
        &seed.path,
        &format!(".lfs-rebuild-{cat_hex}-{op_a}-{nonce_a}"),
    ));

    let receipt = seed.handles.unwrap().compact(&request(0xa1)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    for path in [&own_db, &own_visited, &own_journal_only] {
        assert!(!path.exists(), "own orphan reclaimed: {}", path.display());
    }
    let remaining = artifacts::rebuild_entries(&seed.path);
    let keep_set: BTreeSet<&PathBuf> = keep.iter().collect();
    assert_eq!(
        remaining.len(),
        keep.len(),
        "no leftover of this run beside planted files"
    );
    for path in &remaining {
        assert!(
            keep_set.contains(path),
            "unexpected leftover {}",
            path.display()
        );
    }
    for path in &keep {
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"do not touch",
            "untouched {}",
            path.display()
        );
        std::fs::remove_file(path).unwrap();
    }
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );
}

struct DirModeGuard {
    dir: PathBuf,
    mode: u32,
}

impl Drop for DirModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(self.mode));
    }
}

fn restrict_dir_mode(dir: &Path, mode: u32) -> DirModeGuard {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    let old = std::fs::symlink_metadata(dir).unwrap().mode() & 0o777;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    DirModeGuard {
        dir: dir.to_path_buf(),
        mode: old,
    }
}

/// Simulates an enumeration failure on the Store's parent directory during
/// `settle` without blocking path lookup, WAL writes or unlinks (`0o311` grants
/// `wx` but not `r`): `read_dir` fails `EACCES` while file syscalls still work.
fn make_parent_unlistable_at_settle(store: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let legacy = with_suffix(store, ".compact");
    std::fs::write(&legacy, b"legacy artifact staged at settle").unwrap();
    std::fs::set_permissions(
        store.parent().unwrap(),
        std::fs::Permissions::from_mode(0o311),
    )
    .unwrap();
}

#[test]
fn scratch_enumeration_failure_never_answers_a_clean_settle() {
    // Guards the `clear_artifacts` propagation fix: pre-fix `if let Ok(matches)`
    // swallowed `matching_scratch` errors and answered a clean zero-residue
    // receipt (removing the marker) while new scratch survived.
    let control = seed_fixture();
    let expected = control.handles.unwrap().compact(&request(0xb0)).unwrap();

    // Part A: `settle` after rename fails to enumerate `.lfs-rebuild-*`: returns
    // `Err`, keeps the marker and surviving scratch, and the next run replays the
    // exact report at `G + 1` and settles cleanly.
    let seed = seed_fixture();
    let guard = restrict_dir_mode(seed.path.parent().unwrap(), 0o755);
    let err = seed
        .handles
        .unwrap()
        .compact(&CompactRequest {
            op_id: [0xb1; 16],
            before_settle_hook: Some(make_parent_unlistable_at_settle),
            ..CompactRequest::default()
        })
        .unwrap_err();
    drop(guard);
    assert!(
        matches!(err, HistoryError::Integrity("Store compaction I/O")),
        "settle must propagate enumeration failure, got {err:?}"
    );
    let marker_text = artifacts::read_op_text(&seed.path);
    assert_eq!(
        artifacts::op_field(&marker_text, "installed"),
        Some("1"),
        "write-2 report marker survives unsettled: {marker_text}"
    );
    assert_eq!(
        artifacts::op_field(&marker_text, "op_id"),
        Some(artifacts::hex(&[0xb1; 16]).as_str())
    );
    let legacy_staged = with_suffix(&seed.path, ".compact");
    assert_eq!(
        std::fs::read(&legacy_staged).unwrap(),
        b"legacy artifact staged at settle",
        "no legacy artifact removed before enumeration check"
    );
    let (_, visits) = artifacts::scratch_main(&seed.path);
    assert_eq!(
        visits.len(),
        1,
        "owned .visited scratch survived: {visits:?}"
    );
    {
        let check = reopen(&seed.path);
        assert_eq!(generation(&check), seed.before + 1, "Store already at G+1");
        assert_eq!(
            object_bytes(&check, seed.live).as_slice(),
            seed.live_bytes.as_slice()
        );
    }
    let recovered = reopen(&seed.path).compact(&request(0xb2)).unwrap();
    assert_receipt_matches(&recovered, &expected);
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );

    // Part B: `abort_before_install` on a cooperative stop after write 2 whose
    // scratch enumeration fails keeps the marker breadcrumb (and removes no
    // legacy artifact) instead of settling as clean.
    static HOOK_STOP: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>> =
        std::sync::OnceLock::new();
    fn abort_with_unlistable_parent(store: &Path) {
        let flag = HOOK_STOP.get().expect("stop flag installed").clone();
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let legacy = with_suffix(store, ".compact");
        std::fs::write(&legacy, b"legacy artifact before abort").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            store.parent().unwrap(),
            std::fs::Permissions::from_mode(0o311),
        )
        .unwrap();
    }
    let flag = HOOK_STOP
        .get_or_init(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)))
        .clone();
    flag.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut seed_b = seed_fixture();
    drop(seed_b.handles.take().unwrap());
    let guard = restrict_dir_mode(seed_b.path.parent().unwrap(), 0o755);
    let err_b = reopen(&seed_b.path)
        .compact(&CompactRequest {
            op_id: [0xb6; 16],
            stop: Some(flag),
            before_install_hook: Some(abort_with_unlistable_parent),
            ..CompactRequest::default()
        })
        .unwrap_err();
    drop(guard);
    assert!(
        matches!(err_b, HistoryError::Stopped),
        "expected Stopped, got {err_b:?}"
    );
    let marker_b_path = artifacts::op_path(&seed_b.path);
    assert!(
        marker_b_path.exists(),
        "breadcrumb marker kept after failed clear_artifacts"
    );
    let text_b = std::fs::read_to_string(&marker_b_path).unwrap();
    assert_eq!(artifacts::op_field(&text_b, "installed"), Some("1"));
    assert_eq!(
        artifacts::op_field(&text_b, "op_id"),
        Some(artifacts::hex(&[0xb6; 16]).as_str())
    );
    assert_eq!(
        std::fs::read(with_suffix(&seed_b.path, ".compact")).unwrap(),
        b"legacy artifact before abort",
        "legacy artifact not removed when scratch enumeration failed"
    );
    let (_, visits_b) = artifacts::scratch_main(&seed_b.path);
    assert_eq!(visits_b.len(), 1, "own visited scratch kept: {visits_b:?}");
    {
        let check = reopen(&seed_b.path);
        assert_eq!(generation(&check), seed_b.before, "Store still at G");
        assert!(located(&check, seed_b.dead));
    }
    let settled_b = reopen(&seed_b.path).compact(&request(0xb7)).unwrap();
    assert_eq!(settled_b.path, CompactPath::Rebuild);
    assert_clean_settled_store(
        &seed_b.path,
        seed_b.before + 1,
        seed_b.live,
        &seed_b.live_bytes,
        seed_b.dead,
    );
}

#[derive(Clone, Debug)]
enum EntryShape {
    File(Vec<u8>),
    Link(PathBuf),
    Dir(Vec<u8>),
}

impl EntryShape {
    fn plant(&self, path: &Path) {
        match self {
            Self::File(bytes) => std::fs::write(path, bytes).unwrap(),
            Self::Link(target) => std::os::unix::fs::symlink(target, path).unwrap(),
            Self::Dir(inner) => {
                std::fs::create_dir(path).unwrap();
                std::fs::write(path.join("inner"), inner).unwrap();
            }
        }
    }

    fn assert_at(&self, path: &Path, context: &str) {
        let meta = std::fs::symlink_metadata(path)
            .unwrap_or_else(|e| panic!("{context}: missing {}: {e}", path.display()));
        let ft = meta.file_type();
        match self {
            Self::File(bytes) => {
                assert!(
                    ft.is_file(),
                    "{context}: {} not regular file",
                    path.display()
                );
                assert_eq!(
                    &std::fs::read(path).unwrap(),
                    bytes,
                    "{context}: {} bytes differ",
                    path.display()
                );
            }
            Self::Link(target) => {
                assert!(ft.is_symlink(), "{context}: {} not symlink", path.display());
                assert_eq!(
                    std::fs::read_link(path).unwrap(),
                    *target,
                    "{context}: {} link target differs",
                    path.display()
                );
            }
            Self::Dir(inner) => {
                assert!(
                    ft.is_dir(),
                    "{context}: {} not real directory",
                    path.display()
                );
                assert_eq!(
                    &std::fs::read(path.join("inner")).unwrap(),
                    inner,
                    "{context}: {} inner file differs",
                    path.display()
                );
            }
        }
    }

    fn is_real_dir(&self) -> bool {
        matches!(self, Self::Dir(_))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScratchClass {
    OwnRegular,
    OwnNonRegular,
    KeepAlways,
    Legacy,
    TmpRegular,
    TmpNonRegular,
}

struct PlantedItem {
    class: ScratchClass,
    shape: EntryShape,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MarkerKind {
    Absent = 0,
    Write1 = 1,
    Write2Report = 2,
    LegacyPhase = 3,
    LiveOwner = 4,
    Malformed = 5,
    FutureGeneration = 6,
    NonRegular = 7,
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next_u64() % 100 < percent
    }

    fn hex32(&mut self) -> String {
        let mut out = format!("{:016x}{:016x}", self.next_u64(), self.next_u64());
        out.replace_range(0..2, "ab");
        out
    }
}

fn live_this_pid(pid: Option<u32>, _: Option<u64>, _: Option<u128>, _: Option<u64>) -> bool {
    pid == Some(std::process::id())
}

const SYNTH_DEAD: u64 = 123_457;
const SYNTH_LOGICAL: u64 = 23_456;
const SYNTH_REUSABLE: u64 = 8_192;
const SYNTH_SHRINK: u64 = 65_536;
const SYNTH_PEAK: u64 = 4_096;
const SYNTH_TOTAL: u64 = 987_654;

#[derive(Debug)]
enum ExpectedOutcome {
    Integrity(&'static str),
    Exists(&'static str),
    BusyOp {
        phase: String,
        op: String,
    },
    Ok {
        path: CompactPath,
        gen_before: u64,
        gen_after: u64,
        replay_report: bool,
        has_synth_report: bool,
    },
}

#[derive(Debug)]
struct ModelExpectation {
    outcome: ExpectedOutcome,
    survivors: std::collections::BTreeMap<PathBuf, EntryShape>,
    marker_after: Option<EntryShape>,
    store_gen_after: u64,
    dead_located_after: bool,
    clean_rows: bool,
}

struct RandomCase {
    seed_num: u64,
    trial: usize,
    path: PathBuf,
    seed_before: u64,
    store_gen_before: u64,
    dead_located_before: bool,
    kept_before: i64,
    intents_before: i64,
    live: ObjectId,
    live_bytes: Vec<u8>,
    dead: ObjectId,
    stack: layerfs_history::LayerStackRecord,
    victim: PathBuf,
    req_op: [u8; 16],
    marker_kind: MarkerKind,
    marker_gen: i64,
    marker_op_hex: String,
    marker_phase: String,
    has_report: bool,
    marker_before: EntryShape,
    planted: std::collections::BTreeMap<PathBuf, PlantedItem>,
}

impl RandomCase {
    fn context(&self) -> String {
        format!(
            "seed={} trial={} marker={:?} store_gen_before={} marker_gen={} planted={}",
            self.seed_num,
            self.trial,
            self.marker_kind,
            self.store_gen_before,
            self.marker_gen,
            self.planted.len()
        )
    }

    fn marker_at(&self) -> Option<EntryShape> {
        if self.marker_kind == MarkerKind::Absent {
            None
        } else {
            Some(self.marker_before.clone())
        }
    }

    fn model(&self) -> ModelExpectation {
        let keep_set = |adopt_clear: bool| -> std::collections::BTreeMap<PathBuf, EntryShape> {
            let mut out = std::collections::BTreeMap::new();
            for (path, item) in &self.planted {
                let survives = match item.class {
                    ScratchClass::KeepAlways | ScratchClass::OwnNonRegular => true,
                    ScratchClass::OwnRegular | ScratchClass::TmpRegular => !adopt_clear,
                    ScratchClass::Legacy | ScratchClass::TmpNonRegular => {
                        !adopt_clear || item.shape.is_real_dir()
                    }
                };
                if survives {
                    out.insert(path.clone(), item.shape.clone());
                }
            }
            out
        };
        let has_class = |class: ScratchClass| self.planted.values().any(|i| i.class == class);
        let tmp_real_dir = self
            .planted
            .values()
            .any(|i| i.class == ScratchClass::TmpNonRegular && i.shape.is_real_dir());
        let legacy_real_dir = self
            .planted
            .values()
            .any(|i| i.class == ScratchClass::Legacy && i.shape.is_real_dir());

        let refusal = |outcome: ExpectedOutcome| ModelExpectation {
            outcome,
            survivors: keep_set(false),
            marker_after: self.marker_at(),
            store_gen_after: self.store_gen_before,
            dead_located_after: self.dead_located_before,
            clean_rows: false,
        };

        match self.marker_kind {
            MarkerKind::Malformed => {
                return refusal(ExpectedOutcome::Integrity("unreadable compaction record"));
            }
            MarkerKind::FutureGeneration => {
                return refusal(ExpectedOutcome::Integrity("compaction record generation"));
            }
            MarkerKind::NonRegular => {
                return refusal(ExpectedOutcome::Integrity(
                    "compaction record is not a regular file",
                ));
            }
            MarkerKind::LiveOwner => {
                let phase = if self.marker_phase == "compact" {
                    "mark".to_owned()
                } else {
                    self.marker_phase.clone()
                };
                return refusal(ExpectedOutcome::BusyOp {
                    phase,
                    op: self.marker_op_hex.clone(),
                });
            }
            MarkerKind::Absent => {
                if has_class(ScratchClass::Legacy) {
                    return ModelExpectation {
                        marker_after: None,
                        ..refusal(ExpectedOutcome::Exists("unrecorded compaction artifact"))
                    };
                }
                if has_class(ScratchClass::TmpNonRegular) {
                    return ModelExpectation {
                        marker_after: None,
                        ..refusal(ExpectedOutcome::Integrity(
                            "compaction temporary record is not a regular file",
                        ))
                    };
                }
                if has_class(ScratchClass::OwnNonRegular) {
                    return ModelExpectation {
                        marker_after: None,
                        ..refusal(ExpectedOutcome::Integrity(
                            "compaction scratch is not a regular file",
                        ))
                    };
                }
            }
            MarkerKind::Write1 | MarkerKind::Write2Report | MarkerKind::LegacyPhase => {
                if has_class(ScratchClass::OwnNonRegular) || legacy_real_dir || tmp_real_dir {
                    return ModelExpectation {
                        outcome: ExpectedOutcome::Integrity(
                            "recorded compaction artifact could not be removed",
                        ),
                        survivors: keep_set(true),
                        marker_after: self.marker_at(),
                        store_gen_after: self.store_gen_before,
                        dead_located_after: self.dead_located_before,
                        clean_rows: false,
                    };
                }
                return self.clean_decision_after_clear(Some(self.marker_gen), self.has_report);
            }
        }
        self.clean_decision_after_clear(None, false)
    }

    fn clean_decision_after_clear(
        &self,
        marker_gen: Option<i64>,
        has_report: bool,
    ) -> ModelExpectation {
        let replay =
            marker_gen.is_some_and(|g| self.store_gen_before as i64 == g + 1) && has_report;
        if replay {
            return ModelExpectation {
                outcome: ExpectedOutcome::Ok {
                    path: CompactPath::Rebuild,
                    gen_before: self.marker_gen as u64,
                    gen_after: self.store_gen_before,
                    replay_report: true,
                    has_synth_report: true,
                },
                survivors: self.survivors_after_full_clear(),
                marker_after: None,
                store_gen_after: self.store_gen_before,
                dead_located_after: self.dead_located_before,
                clean_rows: true,
            };
        }
        let fresh = self.store_gen_before == self.seed_before;
        let outcome = if fresh {
            ExpectedOutcome::Ok {
                path: CompactPath::Rebuild,
                gen_before: self.store_gen_before,
                gen_after: self.store_gen_before + 1,
                replay_report: false,
                has_synth_report: has_report,
            }
        } else {
            ExpectedOutcome::Ok {
                path: CompactPath::None,
                gen_before: self.store_gen_before,
                gen_after: self.store_gen_before,
                replay_report: false,
                has_synth_report: has_report,
            }
        };
        ModelExpectation {
            outcome,
            survivors: self.survivors_after_full_clear(),
            marker_after: None,
            store_gen_after: if fresh {
                self.store_gen_before + 1
            } else {
                self.store_gen_before
            },
            dead_located_after: if fresh {
                false
            } else {
                self.dead_located_before
            },
            clean_rows: true,
        }
    }

    fn survivors_after_full_clear(&self) -> std::collections::BTreeMap<PathBuf, EntryShape> {
        self.planted
            .iter()
            .filter(|(_, item)| item.class == ScratchClass::KeepAlways)
            .map(|(path, item)| (path.clone(), item.shape.clone()))
            .collect()
    }
}

fn assert_planted_state(
    case: &RandomCase,
    expected_survivors: &std::collections::BTreeMap<PathBuf, EntryShape>,
    ctx: &str,
) {
    for path in case.planted.keys() {
        if let Some(shape) = expected_survivors.get(path) {
            shape.assert_at(path, ctx);
        } else {
            assert!(
                std::fs::symlink_metadata(path).is_err(),
                "{ctx}: {} unexpectedly still present",
                path.display()
            );
        }
    }
    for path in expected_survivors.keys() {
        assert!(
            case.planted.contains_key(path),
            "{ctx}: model survivor not in planted set"
        );
    }
    let store_name = case
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let rebuild_prefix = format!("{store_name}.lfs-rebuild-");
    let actual_rebuild: std::collections::BTreeSet<PathBuf> =
        artifacts::rebuild_entries(&case.path).into_iter().collect();
    let expected_rebuild: std::collections::BTreeSet<PathBuf> = expected_survivors
        .keys()
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&rebuild_prefix)
        })
        .cloned()
        .collect();
    assert_eq!(
        actual_rebuild, expected_rebuild,
        "{ctx}: exact .lfs-rebuild surviving set differs"
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DrawPolicy {
    Mixed,
    CleanOnly,
    NoLegacy,
}

fn random_own_or_malformed_name(
    rng: &mut SplitMix64,
    store: &Path,
    cat_hex: &str,
    own_pool: &[(String, String)],
    own: bool,
) -> PathBuf {
    let stem = |cat: &str, op: &str, nonce: &str, ext: &str, side: &str| {
        with_suffix(
            store,
            &format!(".lfs-rebuild-{cat}-{op}-{nonce}.{ext}{side}"),
        )
    };
    if own {
        let (op, nonce) = &own_pool[rng.below(own_pool.len())];
        let ext = if rng.chance(50) { "db" } else { "visited" };
        let side = ["", "", "-journal", "-wal", "-shm", "-mj0001", "-mj"][rng.below(7)];
        return stem(cat_hex, op, nonce, ext, side);
    }
    let op = rng.hex32();
    let nonce = rng.hex32();
    match rng.below(9) {
        0 => stem(cat_hex, &op.to_uppercase(), &nonce, "db", ""),
        1 => stem(cat_hex, "abcd", &nonce, "db", ""),
        2 => stem(cat_hex, &format!("{op}a"), &nonce, "db", ""),
        3 => stem(cat_hex, &op, &nonce[..16], "visited", ""),
        4 => stem(cat_hex, &op, &nonce, "tmp", ""),
        5 => with_suffix(&stem(cat_hex, &op, &nonce, "db", ""), ".bak"),
        6 => stem(cat_hex, &op, &nonce, "db", "-wal2"),
        7 => stem(cat_hex, &op, &nonce, "DB", ""),
        _ => with_suffix(store, &format!(".lfs-rebuild-{cat_hex}-{op}")),
    }
}

#[test]
fn randomized_scratch_and_marker_states_match_the_custody_model() {
    let seed_num = std::env::var("LAYERFS_TEST_SEED")
        .ok()
        .and_then(|text| {
            let text = text.trim();
            text.parse::<u64>()
                .ok()
                .or_else(|| u64::from_str_radix(text.trim_start_matches("0x"), 16).ok())
        })
        .unwrap_or(0x0004_716a_2026_1229);
    eprintln!("randomized_scratch_and_marker_states_match_the_custody_model seed={seed_num}");
    let mut rng = SplitMix64(seed_num);
    let trials = 32usize;
    let mut counts = [0usize; 8];
    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    let mut phase2_count = 0usize;
    let mut saw_fresh_rebuild = false;
    let mut saw_replay = false;
    let mut saw_none = false;

    for trial in 0..trials {
        let marker_kind = match trial % 8 {
            0 => MarkerKind::Absent,
            1 => MarkerKind::Write1,
            2 => MarkerKind::Write2Report,
            3 => MarkerKind::LegacyPhase,
            4 => MarkerKind::LiveOwner,
            5 => MarkerKind::Malformed,
            6 => MarkerKind::FutureGeneration,
            _ => MarkerKind::NonRegular,
        };
        // A few fixed-shape archetypes mixed with random draws guarantee every
        // terminal outcome and both `.compact-op.tmp` refusals on every seed.
        let policy = match trial {
            0 | 2 | 24 => DrawPolicy::CleanOnly,
            8 | 16 => DrawPolicy::NoLegacy,
            _ => DrawPolicy::Mixed,
        };
        let mut seed = seed_fixture();
        let seed_before = seed.before;
        let live = seed.live;
        let live_bytes = seed.live_bytes.clone();
        let dead = seed.dead;
        let stack = seed.stack.clone();
        let pre_advanced = matches!(trial, 2 | 24) || (trial != 0 && rng.chance(40));
        if pre_advanced {
            let pre = seed
                .handles
                .take()
                .unwrap()
                .compact(&request(0xd0))
                .unwrap();
            assert_eq!(pre.path, CompactPath::Rebuild, "pre-advance rebuilds");
        } else {
            drop(seed.handles.take().unwrap());
        }
        let (store_gen_before, dead_located_before, kept_before, intents_before) = {
            let h = reopen(&seed.path);
            let values = (
                generation(&h),
                located(&h, dead),
                table_rows(&seed.path, "kept_node"),
                table_rows(&seed.path, "gc_intent"),
            );
            drop(h);
            values
        };
        assert_eq!(
            store_gen_before,
            if pre_advanced {
                seed_before + 1
            } else {
                seed_before
            }
        );
        assert_eq!(dead_located_before, !pre_advanced);

        let path = seed.path.clone();
        let cat_hex = artifacts::hex(catalog_id().as_slice());
        let first = if cat_hex.starts_with('0') { '1' } else { '0' };
        let other_cat = format!("{first}{}", &cat_hex[1..]);
        let victim = seed.path.with_file_name("planted-victim-target");
        std::fs::write(&victim, b"victim-target-sentinel").unwrap();

        let own_pool: Vec<(String, String)> = (0..3).map(|_| (rng.hex32(), rng.hex32())).collect();
        let mut planted: std::collections::BTreeMap<PathBuf, PlantedItem> =
            std::collections::BTreeMap::new();
        if trial == 8 {
            let name = with_suffix(&path, ".compact-op.tmp");
            let shape = EntryShape::Link(victim.clone());
            shape.plant(&name);
            planted.insert(
                name,
                PlantedItem {
                    class: ScratchClass::TmpNonRegular,
                    shape,
                },
            );
        } else if trial == 16 {
            let name = with_suffix(&path, ".compact-op.tmp");
            let shape = EntryShape::Dir(b"forced-tmp-dir-inner".to_vec());
            shape.plant(&name);
            planted.insert(
                name,
                PlantedItem {
                    class: ScratchClass::TmpNonRegular,
                    shape,
                },
            );
        }
        let draws = 5 + rng.below(10);
        for draw in 0..draws {
            let mut tag = rng.below(100);
            if policy == DrawPolicy::NoLegacy && (66..76).contains(&tag) {
                tag = 10;
            }
            let shape_bytes = format!("planted-{trial}-{draw}-payload").into_bytes();
            let inner_bytes = format!("inner-{trial}-{draw}").into_bytes();
            let (name, class, shape) = if policy == DrawPolicy::CleanOnly {
                match tag {
                    0..=49 => (
                        random_own_or_malformed_name(&mut rng, &path, &cat_hex, &own_pool, true),
                        ScratchClass::OwnRegular,
                        EntryShape::File(shape_bytes),
                    ),
                    50..=59 => (
                        with_suffix(&path, ".compact-op.tmp"),
                        ScratchClass::TmpRegular,
                        EntryShape::File(shape_bytes),
                    ),
                    60..=79 => {
                        let op = own_pool[rng.below(own_pool.len())].0.clone();
                        let nonce = own_pool[rng.below(own_pool.len())].1.clone();
                        let name = with_suffix(
                            &path,
                            &format!(".lfs-rebuild-{other_cat}-{op}-{nonce}.db-wal"),
                        );
                        (
                            name,
                            ScratchClass::KeepAlways,
                            EntryShape::File(shape_bytes),
                        )
                    }
                    _ => (
                        random_own_or_malformed_name(&mut rng, &path, &cat_hex, &own_pool, false),
                        ScratchClass::KeepAlways,
                        EntryShape::File(shape_bytes),
                    ),
                }
            } else if tag < 30 {
                (
                    random_own_or_malformed_name(&mut rng, &path, &cat_hex, &own_pool, true),
                    ScratchClass::OwnRegular,
                    EntryShape::File(shape_bytes),
                )
            } else if tag < 36 {
                let name = random_own_or_malformed_name(&mut rng, &path, &cat_hex, &own_pool, true);
                let shape = if rng.chance(60) {
                    EntryShape::Link(victim.clone())
                } else {
                    EntryShape::Dir(inner_bytes)
                };
                (name, ScratchClass::OwnNonRegular, shape)
            } else if tag < 52 {
                let op = own_pool[rng.below(own_pool.len())].0.clone();
                let nonce = own_pool[rng.below(own_pool.len())].1.clone();
                let ext = if rng.chance(50) { "db" } else { "visited" };
                let side = ["", "-wal", "-shm", "-mj0001"][rng.below(4)];
                let name = with_suffix(
                    &path,
                    &format!(".lfs-rebuild-{other_cat}-{op}-{nonce}.{ext}{side}"),
                );
                let shape = match rng.below(3) {
                    0 => EntryShape::Link(victim.clone()),
                    1 => EntryShape::Dir(inner_bytes),
                    _ => EntryShape::File(shape_bytes),
                };
                (name, ScratchClass::KeepAlways, shape)
            } else if tag < 66 {
                let name =
                    random_own_or_malformed_name(&mut rng, &path, &cat_hex, &own_pool, false);
                let shape = match rng.below(3) {
                    0 => EntryShape::Link(victim.clone()),
                    1 => EntryShape::Dir(inner_bytes),
                    _ => EntryShape::File(shape_bytes),
                };
                (name, ScratchClass::KeepAlways, shape)
            } else if tag < 76 {
                let suffixes = [
                    ".compact",
                    ".compact-journal",
                    ".compact-wal",
                    ".compact-shm",
                    ".compact-visited",
                    ".compact-visited-journal",
                    ".compact-mj0001",
                    ".compact-mjxyz",
                ];
                let name = with_suffix(&path, suffixes[rng.below(suffixes.len())]);
                let shape = match rng.below(4) {
                    0 => EntryShape::Link(victim.clone()),
                    1 => EntryShape::Dir(inner_bytes),
                    _ => EntryShape::File(shape_bytes),
                };
                (name, ScratchClass::Legacy, shape)
            } else if tag < 89 {
                let name = with_suffix(&path, ".compact-op.tmp");
                (
                    name,
                    ScratchClass::TmpRegular,
                    EntryShape::File(shape_bytes),
                )
            } else {
                let name = with_suffix(&path, ".compact-op.tmp");
                let shape = if rng.chance(50) {
                    EntryShape::Link(victim.clone())
                } else {
                    EntryShape::Dir(inner_bytes)
                };
                (name, ScratchClass::TmpNonRegular, shape)
            };
            if planted.contains_key(&name) {
                continue;
            }
            shape.plant(&name);
            planted.insert(name, PlantedItem { class, shape });
        }

        counts[marker_kind as usize] += 1;
        let mut marker_op = [0u8; 16];
        marker_op[..8].copy_from_slice(&rng.next_u64().to_le_bytes());
        marker_op[8..].copy_from_slice(&rng.next_u64().to_le_bytes());
        let marker_op_hex = artifacts::hex(&marker_op);
        let mut req_op = [0u8; 16];
        req_op[..8].copy_from_slice(&rng.next_u64().to_le_bytes());
        req_op[8..].copy_from_slice(&rng.next_u64().to_le_bytes());
        assert_ne!(req_op, marker_op);

        let (marker_gen, marker_phase, has_report, marker_before): (i64, String, bool, EntryShape) =
            match marker_kind {
                MarkerKind::Absent => (
                    store_gen_before as i64,
                    String::new(),
                    false,
                    EntryShape::File(Vec::new()),
                ),
                MarkerKind::Write1 | MarkerKind::Write2Report | MarkerKind::LegacyPhase => {
                    let back = if trial == 2 { 1 } else { rng.below(2) as i64 };
                    let mgen = store_gen_before as i64 - back;
                    let mphase = if marker_kind == MarkerKind::LegacyPhase {
                        let phases = ["admission", "mark", "build", "verify", "install", "cleanup"];
                        phases[rng.below(phases.len())].to_owned()
                    } else {
                        "compact".to_owned()
                    };
                    let mut text = artifacts::legacy_op_text(
                        marker_op,
                        mgen,
                        &mphase,
                        catalog_id().as_slice(),
                        None,
                    );
                    let mut synth = false;
                    if marker_kind == MarkerKind::Write2Report {
                        text = artifacts::append_installed(
                            &text,
                            SYNTH_DEAD,
                            SYNTH_LOGICAL,
                            SYNTH_REUSABLE,
                            SYNTH_SHRINK,
                            SYNTH_PEAK,
                            SYNTH_TOTAL,
                        );
                        synth = true;
                    }
                    if rng.chance(30) {
                        text = artifacts::without_line(&text, "returned");
                    } else if rng.chance(50) {
                        text = text.replace("returned=0\n", "returned=1\n");
                    }
                    if rng.chance(30) {
                        text = artifacts::without_line(&text, "owner_pid_namespace");
                    }
                    let shape = EntryShape::File(text.as_bytes().to_vec());
                    std::fs::write(artifacts::op_path(&path), &text).unwrap();
                    (mgen, mphase, synth, shape)
                }
                MarkerKind::LiveOwner => {
                    let mgen = store_gen_before as i64;
                    let mphase = ["compact", "verify", "admission"][rng.below(3)].to_owned();
                    let text = artifacts::legacy_op_text(
                        marker_op,
                        mgen,
                        &mphase,
                        catalog_id().as_slice(),
                        Some(std::process::id()),
                    );
                    let shape = EntryShape::File(text.as_bytes().to_vec());
                    std::fs::write(artifacts::op_path(&path), &text).unwrap();
                    (mgen, mphase, false, shape)
                }
                MarkerKind::Malformed => {
                    let mgen = store_gen_before as i64;
                    let good = artifacts::legacy_op_text(
                        marker_op,
                        mgen,
                        "mark",
                        catalog_id().as_slice(),
                        None,
                    );
                    let bad = match rng.below(3) {
                        0 => "garbage line without separator\n".to_owned(),
                        1 => good.replace("version=1", "version=7"),
                        _ => artifacts::without_line(&good, "op_id"),
                    };
                    let shape = EntryShape::File(bad.as_bytes().to_vec());
                    std::fs::write(artifacts::op_path(&path), &bad).unwrap();
                    (mgen, "mark".to_owned(), false, shape)
                }
                MarkerKind::FutureGeneration => {
                    let mgen = store_gen_before as i64 + 1 + rng.below(3) as i64;
                    let text = artifacts::legacy_op_text(
                        marker_op,
                        mgen,
                        "compact",
                        catalog_id().as_slice(),
                        None,
                    );
                    let shape = EntryShape::File(text.as_bytes().to_vec());
                    std::fs::write(artifacts::op_path(&path), &text).unwrap();
                    (mgen, "compact".to_owned(), false, shape)
                }
                MarkerKind::NonRegular => {
                    let mgen = store_gen_before as i64;
                    let shape = if rng.chance(50) {
                        EntryShape::Link(victim.clone())
                    } else {
                        EntryShape::Dir(b"marker-dir-inner-sentinel".to_vec())
                    };
                    shape.plant(&artifacts::op_path(&path));
                    (mgen, "compact".to_owned(), false, shape)
                }
            };

        let case = RandomCase {
            seed_num,
            trial,
            path: path.clone(),
            seed_before,
            store_gen_before,
            dead_located_before,
            kept_before,
            intents_before,
            live,
            live_bytes,
            dead,
            stack,
            victim,
            req_op,
            marker_kind,
            marker_gen,
            marker_op_hex,
            marker_phase,
            has_report,
            marker_before,
            planted,
        };
        let model = case.model();
        let result = reopen(&case.path).compact(&CompactRequest {
            op_id: case.req_op,
            owner_live: if marker_kind == MarkerKind::LiveOwner {
                Some(live_this_pid)
            } else {
                Some(never_live)
            },
            ..CompactRequest::default()
        });
        let ctx = case.context();
        let refused = result.is_err();
        let expected_outcome = &model.outcome;
        match (&result, expected_outcome) {
            (Err(HistoryError::Integrity(got)), ExpectedOutcome::Integrity(want)) => {
                assert_eq!(got, want, "{ctx}: Integrity reason");
            }
            (Err(HistoryError::Exists(got)), ExpectedOutcome::Exists(want)) => {
                assert_eq!(got, want, "{ctx}: Exists reason");
            }
            (Err(HistoryError::BusyOp(state)), ExpectedOutcome::BusyOp { phase, op }) => {
                assert_eq!(
                    state.kind,
                    layerfs_history::GcIntentKind::Compaction,
                    "{ctx}"
                );
                assert_eq!(
                    state.phase.as_deref(),
                    Some(phase.as_str()),
                    "{ctx}: BusyOp phase"
                );
                assert_eq!(&state.op, op, "{ctx}: BusyOp op");
            }
            (
                Ok(receipt),
                ExpectedOutcome::Ok {
                    path,
                    gen_before,
                    gen_after,
                    replay_report,
                    has_synth_report,
                },
            ) => {
                assert_eq!(receipt.path, *path, "{ctx}: path");
                assert_eq!(receipt.generation_before, *gen_before, "{ctx}: gen_before");
                assert_eq!(receipt.generation_after, *gen_after, "{ctx}: gen_after");
                assert!(
                    receipt.residue.artifacts.is_empty(),
                    "{ctx}: residue {:?}",
                    receipt.residue
                );
                assert_eq!(receipt.residue.bytes, 0, "{ctx}: residue bytes");
                if *replay_report {
                    assert_eq!(receipt.dead_bytes_bound, SYNTH_DEAD, "{ctx}: replayed dead");
                    assert_eq!(
                        receipt.logical_discarded, SYNTH_LOGICAL,
                        "{ctx}: replayed logical"
                    );
                    assert_eq!(
                        receipt.backend_reusable, SYNTH_REUSABLE,
                        "{ctx}: replayed reusable"
                    );
                    assert_eq!(
                        receipt.physical_shrink, SYNTH_SHRINK,
                        "{ctx}: replayed shrink"
                    );
                    assert_eq!(receipt.peak_temp_bytes, SYNTH_PEAK, "{ctx}: replayed peak");
                } else if *has_synth_report {
                    assert_ne!(
                        receipt.dead_bytes_bound, SYNTH_DEAD,
                        "{ctx}: synthetic report must never replay unless Store is marker_gen+1"
                    );
                }
                if *replay_report {
                    saw_replay = true;
                } else if *path == CompactPath::Rebuild {
                    saw_fresh_rebuild = true;
                } else if *path == CompactPath::None {
                    saw_none = true;
                }
            }
            _ => {
                panic!("{ctx}: unexpected compact result {result:?} vs model {expected_outcome:?}")
            }
        }
        if refused {
            err_count += 1;
        } else {
            ok_count += 1;
        }

        assert_planted_state(&case, &model.survivors, &ctx);
        let marker_path = artifacts::op_path(&case.path);
        match &model.marker_after {
            Some(shape) => shape.assert_at(&marker_path, &format!("{ctx}: marker")),
            None => assert!(
                std::fs::symlink_metadata(&marker_path).is_err(),
                "{ctx}: marker should be absent"
            ),
        }
        assert_eq!(
            std::fs::read(&case.victim).unwrap(),
            b"victim-target-sentinel",
            "{ctx}: victim target touched"
        );

        {
            let h = reopen(&case.path);
            assert_eq!(
                generation(&h),
                model.store_gen_after,
                "{ctx}: Store generation"
            );
            assert!(
                case.store_gen_before.abs_diff(model.store_gen_after) <= 1,
                "{ctx}: generation moved by more than 1"
            );
            assert_eq!(
                object_bytes(&h, case.live).as_slice(),
                case.live_bytes.as_slice(),
                "{ctx}: live bytes"
            );
            assert_eq!(
                located(&h, case.dead),
                model.dead_located_after,
                "{ctx}: dead located"
            );
            assert_eq!(
                h.history
                    .layer_stack(case.stack.id)
                    .unwrap()
                    .unwrap()
                    .head_layer,
                case.stack.head_layer,
                "{ctx}: LayerStack head changed"
            );
            let kept_after = table_rows(&case.path, "kept_node");
            let intents_after = table_rows(&case.path, "gc_intent");
            if model.clean_rows {
                assert_eq!(kept_after, 0, "{ctx}: kept_node not cleared");
                assert_eq!(intents_after, 0, "{ctx}: gc_intent not cleared");
            } else {
                assert_eq!(kept_after, case.kept_before, "{ctx}: kept_node changed");
                assert_eq!(
                    intents_after, case.intents_before,
                    "{ctx}: gc_intent changed"
                );
            }
        }

        if refused && (trial % 2 == 1 || rng.chance(25)) {
            phase2_count += 1;
            // Reverse direction: remove only the blocking hazards (keep every
            // KeepAlways foreign/malformed entry and own regular scratch), then
            // verify the next compaction succeeds and cleans owned scratch.
            if let Ok(meta) = std::fs::symlink_metadata(&marker_path) {
                if meta.file_type().is_dir() {
                    std::fs::remove_dir_all(&marker_path).unwrap();
                } else {
                    std::fs::remove_file(&marker_path).unwrap();
                }
            }
            for (p, item) in &case.planted {
                if matches!(
                    item.class,
                    ScratchClass::KeepAlways | ScratchClass::OwnRegular | ScratchClass::TmpRegular
                ) {
                    continue;
                }
                if std::fs::symlink_metadata(p).is_ok() {
                    if item.shape.is_real_dir() {
                        std::fs::remove_dir_all(p).unwrap();
                    } else {
                        std::fs::remove_file(p).unwrap();
                    }
                }
            }
            let recovered = reopen(&case.path)
                .compact(&CompactRequest {
                    op_id: case.req_op,
                    owner_live: Some(never_live),
                    ..CompactRequest::default()
                })
                .unwrap_or_else(|e| panic!("{ctx}: phase-2 recovery compact failed: {e:?}"));
            assert!(
                recovered.residue.artifacts.is_empty(),
                "{ctx}: phase-2 residue"
            );
            let expected_gen = if case.store_gen_before == case.seed_before {
                assert_eq!(recovered.path, CompactPath::Rebuild, "{ctx}: phase-2 path");
                case.store_gen_before + 1
            } else {
                assert_eq!(recovered.path, CompactPath::None, "{ctx}: phase-2 path");
                case.store_gen_before
            };
            assert!(
                expected_gen - case.store_gen_before <= 1,
                "{ctx}: phase-2 bump > 1"
            );
            let expected_keep: std::collections::BTreeMap<PathBuf, EntryShape> = case
                .planted
                .iter()
                .filter(|(_, item)| item.class == ScratchClass::KeepAlways)
                .map(|(p, item)| (p.clone(), item.shape.clone()))
                .collect();
            assert_planted_state(&case, &expected_keep, &format!("{ctx}: phase-2"));
            assert!(
                std::fs::symlink_metadata(&marker_path).is_err(),
                "{ctx}: phase-2 marker absent"
            );
            assert_eq!(
                std::fs::read(&case.victim).unwrap(),
                b"victim-target-sentinel"
            );
            let h = reopen(&case.path);
            assert_eq!(generation(&h), expected_gen, "{ctx}: phase-2 generation");
            assert_eq!(
                object_bytes(&h, case.live).as_slice(),
                case.live_bytes.as_slice()
            );
            assert!(!located(&h, case.dead), "{ctx}: phase-2 dead collected");
            assert_eq!(table_rows(&case.path, "kept_node"), 0);
            assert_eq!(table_rows(&case.path, "gc_intent"), 0);
        }
    }
    assert_eq!(
        counts,
        [4, 4, 4, 4, 4, 4, 4, 4],
        "every marker kind exercised equally"
    );
    assert!(
        saw_fresh_rebuild && saw_replay && saw_none,
        "Rebuild, Replay and None paths all exercised"
    );
    assert!(
        ok_count >= 3 && err_count >= 16 && phase2_count >= 8,
        "coverage floors (guaranteed by trial design for any seed): ok={ok_count} err={err_count} phase2={phase2_count}"
    );
    eprintln!(
        "randomized summary seed={seed_num} ok={ok_count} err={err_count} phase2={phase2_count}"
    );
}
