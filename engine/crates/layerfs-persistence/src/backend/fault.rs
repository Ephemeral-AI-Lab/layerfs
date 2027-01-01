//! Test-only fault injection switches for Store panic recovery (`#214`)
//! and the stage boundaries of `store.upgrade` (stopfix E1, [`stage`]),
//! compiled only when the `store-fault` feature is enabled.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// One-shot panic injection points inside Store persistence paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
pub enum FaultPoint {
    /// Inside SQLite `upgrade` scoped watcher section.
    SqliteUpgrade = 0,
    /// Inside PostgreSQL `upgrade` scoped cancel-watcher section.
    PostgresUpgrade = 1,
    /// Inside SQLite WAL `Checkpointer` pass under its `pass` lock.
    CheckpointPass = 2,
    /// Inside the idle TRUNCATE's fullfsync guard.
    CheckpointIdle = 3,
    /// A routine PASSIVE SQL error.
    CheckpointPassiveError = 4,
    /// An automatic idle writer-lane error.
    CheckpointLaneError = 5,
    /// A WAL metadata error.
    CheckpointWalError = 6,
    /// An idle `checkpoint_fullfsync=1` error.
    CheckpointArmError = 7,
    /// An idle TRUNCATE SQL error.
    CheckpointTruncateError = 8,
    /// An idle `checkpoint_fullfsync=0` restoration error.
    CheckpointRestoreError = 9,
    /// A Store metadata error while selecting the adaptive threshold.
    CheckpointThresholdError = 10,
    /// A commit's NOOP log probe SQL error.
    CheckpointProbeError = 11,
}

static ARMED: [AtomicBool; 12] = [const { AtomicBool::new(false) }; 12];
static ERROR_ARMED: [AtomicBool; 12] = [const { AtomicBool::new(false) }; 12];

/// Keeps `point` armed until dropped (if not already consumed).
pub struct FaultGuard {
    point: FaultPoint,
    error: bool,
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        let armed = if self.error { &ERROR_ARMED } else { &ARMED };
        armed[self.point as usize].store(false, Ordering::Release);
    }
}

/// Arms a one-shot panic at `point`; disarms automatically on drop.
pub fn arm(point: FaultPoint) -> FaultGuard {
    ARMED[point as usize].store(true, Ordering::Release);
    FaultGuard {
        point,
        error: false,
    }
}

/// Arms a one-shot `BackendError::Unknown` at `point`.
pub fn arm_error(point: FaultPoint) -> FaultGuard {
    ERROR_ARMED[point as usize].store(true, Ordering::Release);
    FaultGuard { point, error: true }
}

/// Panics once if `point` is armed.
pub(crate) fn hit(point: FaultPoint) {
    if ARMED[point as usize].swap(false, Ordering::AcqRel) {
        panic!("store-fault: {point:?}");
    }
}

/// Returns whether one SQL/OS error should be injected at `point`.
pub(crate) fn error(point: FaultPoint) -> bool {
    ERROR_ARMED[point as usize].swap(false, Ordering::AcqRel)
}

/// SQLite log probes that ran while the writer lane was held, and outside it.
static PROBES: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// Counts one log probe by whether the writer lane was held as it ran.
pub(crate) fn probed(held: bool) {
    PROBES[usize::from(!held)].fetch_add(1, Ordering::AcqRel);
}

/// The log probes of this process so far: inside the writer lane, outside it.
pub fn probes() -> [usize; 2] {
    [&PROBES[0], &PROBES[1]].map(|count| count.load(Ordering::Acquire))
}

/// A stage boundary of a Store call whose stages run inside this crate
/// (stopfix E1): `store.upgrade`'s run on the call's phase thread, out of
/// reach of `layerfs-store`'s `admin/stage.rs` gate, so the same gate is
/// here. A process that carries `LAYERFS_STAGE_GATE` (a Unix socket path)
/// and `LAYERFS_STAGE_POINT` naming `point` (one of its comma-separated
/// points, each met in turn on a new connection) connects there, writes the
/// point's name and a newline, and waits for one byte: none (the test
/// `SIGKILL`s it), `S` (a cooperative stop was sent: it waits, at most 30 s,
/// until `stopped()` reads true, answers `s`, and goes on to the call's own
/// next stop check), or any other (it goes on). Every other process and
/// point passes straight through.
pub(crate) fn stage(point: &str, stopped: &dyn Fn() -> bool) {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    let Some(path) = std::env::var_os("LAYERFS_STAGE_GATE") else {
        return;
    };
    if !std::env::var("LAYERFS_STAGE_POINT")
        .is_ok_and(|named| named.split(',').any(|named| named == point))
    {
        return;
    }
    let Ok(mut gate) = std::os::unix::net::UnixStream::connect(path) else {
        return;
    };
    if gate.write_all(format!("{point}\n").as_bytes()).is_err() {
        return;
    }
    let mut reply = [0u8; 1];
    if !matches!(gate.read(&mut reply), Ok(1)) || reply[0] != b'S' {
        return;
    }
    let until = Instant::now() + Duration::from_secs(30);
    while !stopped() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    let seen = if stopped() { b"s" } else { b"n" };
    let _ = gate.write_all(seen);
}
