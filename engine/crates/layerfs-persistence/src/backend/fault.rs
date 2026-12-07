//! Test-only fault injection switches for Store panic recovery (`#214`)
//! and the stage boundaries of `store.upgrade` (stopfix E1, [`stage`]),
//! compiled only when the `store-fault` feature is enabled.
use std::sync::atomic::{AtomicBool, Ordering};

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
}

static ARMED: [AtomicBool; 3] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];

/// Keeps `point` armed until dropped (if not already consumed).
pub struct FaultGuard {
    point: FaultPoint,
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        ARMED[self.point as usize].store(false, Ordering::Release);
    }
}

/// Arms a one-shot panic at `point`; disarms automatically on drop.
pub fn arm(point: FaultPoint) -> FaultGuard {
    ARMED[point as usize].store(true, Ordering::Release);
    FaultGuard { point }
}

/// Panics once if `point` is armed.
pub(crate) fn hit(point: FaultPoint) {
    if ARMED[point as usize].swap(false, Ordering::AcqRel) {
        panic!("store-fault: {point:?}");
    }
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
