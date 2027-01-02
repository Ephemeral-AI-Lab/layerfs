//! PR-6a restart, lost-reply, legacy-marker and scratch-custody cases for
//! SQLite compaction without persisted progress phases.
mod model;
mod scratch;

use super::*;
use crate::artifacts;
use layerfs_history::HistoryError;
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
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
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
    assert_eq!(got, expected);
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
    let text = artifacts::read_op_text(store);
    let held = compact_op_status(store).expect("install marker exists");
    assert!(!held.returned, "lock held until the run exits");
    assert_eq!(held.status(true).state, "busy");
    assert_eq!(
        held.status(false).state,
        "busy",
        "the lock alone is sufficient"
    );
    MARK_SNAPSHOTS.lock().unwrap().push(text);
}

#[test]
fn marker_has_invariant_phase_two_writes_and_null_intent_phase() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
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
    assert_eq!(artifacts::op_field(&snaps[0], "returned"), None);
    assert_eq!(artifacts::op_field(&snaps[0], "installed"), Some("1"));
    assert_clean_settled_store(
        &seed.path,
        seed.before + 1,
        seed.live,
        &seed.live_bytes,
        seed.dead,
    );

    // Before write 2 (stopped during verify), the marker is the admission write:
    // No report or returned bit is stored, even after the caller saw the error.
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
    assert_eq!(artifacts::op_field(&text, "returned"), None);
    assert!(compact_op_status(&verify_seed.path).unwrap().returned);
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
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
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
    let locked_text = artifacts::read_op_text(&seed.path);
    let locked = compact_op_status(&seed.path).unwrap();
    assert!(!locked.returned, "the child still holds the marker lock");
    assert_eq!(locked.status(true).state, "busy");
    let status = child.kill();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(9), "child SIGKILLed: {status:?}");
    let _ = std::fs::remove_file(&gate);

    // Exact post-rename, pre-settle state left by SIGKILL (no Drop ran).
    artifacts::assert_raw_phase_compact(&seed.path);
    let text = artifacts::read_op_text(&seed.path);
    assert_eq!(artifacts::op_field(&text, "installed"), Some("1"));
    assert_eq!(text, locked_text, "losing the lock needs no marker rewrite");
    assert_eq!(artifacts::op_field(&text, "returned"), None);
    let unlocked = compact_op_status(&seed.path).unwrap();
    assert!(unlocked.returned, "SIGKILL released the marker lock");
    assert_eq!(unlocked.status(true).state, "unresolved");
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
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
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
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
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
fn a_foreign_catalog_or_truncated_receipt_never_authorizes_cleanup() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let seed = seed_fixture();
    let error = seed
        .handles
        .unwrap()
        .compact(&request_at([0x39; 16], CompactFailpoint::AfterInstall))
        .unwrap_err();
    assert!(matches!(error, HistoryError::UnknownOutcome));
    let path = artifacts::op_path(&seed.path);
    let original = artifacts::read_op_text(&seed.path);
    let files = artifacts::rebuild_entries(&seed.path);
    for damaged in [
        original.replace("catalog_id=", "catalog_id=00"),
        artifacts::without_line(&original, "installed"),
        artifacts::without_line(&original, "installed_dead"),
        artifacts::without_line(&original, "installed_kept_refs"),
        artifacts::without_line(&original, "installed_kept_capped"),
    ] {
        std::fs::write(&path, &damaged).unwrap();
        let err = reopen(&seed.path).compact(&request(0x3a)).unwrap_err();
        assert!(matches!(err, HistoryError::Integrity(_)), "{err:?}");
        assert_eq!(artifacts::read_op_text(&seed.path), damaged);
        assert_eq!(artifacts::rebuild_entries(&seed.path), files);
    }
    std::fs::write(path, original).unwrap();
    let replay = reopen(&seed.path).compact(&request(0x3b)).unwrap();
    assert_eq!(replay.path, CompactPath::Rebuild);
    assert_eq!(replay.generation_before, seed.before);
}

#[test]
fn legacy_v1_markers_keep_six_phases_and_missing_optional_fields() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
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
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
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
