//! Stage boundaries of the long Store calls (stopfix E1, rule S1): a named
//! point between two stages of `store.move`, `store.upgrade`,
//! `backup.create`, `backup.restore` and `project.init`, where a test parks
//! the call's process to stop it exactly there, with no timing race.
//!
//! `stage!("<call>", "<Point>", <stopped>)` (or `stage!(when <cond>, "<call>",
//! "<Point>", <stopped>)`, a point reached only where `<cond>` holds)
//! compiles to nothing unless the
//! `store-fault` feature (tests only; never a default) is on. With it, a
//! process that carries both `LAYERFS_STAGE_GATE` (a Unix socket path) and
//! `LAYERFS_STAGE_POINT` naming `<call>:<Point>` (one of its comma-separated
//! points, each met in turn on a new connection) connects to that socket
//! when it reaches the point, writes the point's name and a newline, and
//! waits for one byte:
//! - none, because the test `SIGKILL`s the process: the kill lands there;
//! - `S`: the test sent a cooperative stop (`SIGINT`, `SIGTERM`); the call
//!   waits (bounded) until `<stopped>` reads true, answers `s`, and goes
//!   on, so its own next stop check meets the stop;
//! - any other byte, or the socket closing: the call goes on.
//!
//! Every other process, and every other point, passes straight through.

/// Without `store-fault`: nothing at all.
#[cfg(all(unix, not(feature = "store-fault")))]
macro_rules! stage {
    ($call:literal, $point:literal, $stopped:expr) => {};
    (when $cond:expr, $call:literal, $point:literal, $stopped:expr) => {};
}

/// With `store-fault`: [`gate::reach`] at the named point.
#[cfg(all(unix, feature = "store-fault"))]
macro_rules! stage {
    ($call:literal, $point:literal, $stopped:expr) => {
        $crate::admin::stage::gate::reach(concat!($call, ":", $point), &|| $stopped)
    };
    (when $cond:expr, $call:literal, $point:literal, $stopped:expr) => {
        if $cond {
            $crate::admin::stage::gate::reach(concat!($call, ":", $point), &|| $stopped)
        }
    };
}
#[cfg(unix)]
pub(crate) use stage;

#[cfg(all(unix, not(feature = "store-fault")))]
pub(crate) use nix::unistd::close as close_piece;

/// Model a full disk reported at close, after the successful staging write.
#[cfg(all(unix, feature = "store-fault"))]
pub(crate) fn close_piece(file: std::fs::File) -> nix::Result<()> {
    nix::unistd::close(file)?;
    if std::env::var("LAYERFS_FAIL_MOVE_CLOSE").is_ok() {
        return Err(nix::errno::Errno::ENOSPC);
    }
    Ok(())
}

/// The wait a Store-record lock takes: `wait` itself without `store-fault`.
#[cfg(not(feature = "store-fault"))]
pub(crate) fn lock_wait(wait: std::time::Duration) -> std::time::Duration {
    wait
}

/// With `store-fault`: a test's bounded override of the entity wait
/// ([`super::fault::set_store_lock_wait`]), so a lock test cannot wait 120 s.
#[cfg(feature = "store-fault")]
pub(crate) fn lock_wait(wait: std::time::Duration) -> std::time::Duration {
    super::fault::store_lock_wait(wait)
}

/// The test side of a stage boundary, compiled with `store-fault` only.
#[cfg(feature = "store-fault")]
pub mod gate {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    /// The socket a parked call connects to.
    pub const GATE_ENV: &str = "LAYERFS_STAGE_GATE";
    /// The points, `<call>:<Point>` separated by commas, at which the call parks.
    pub const POINT_ENV: &str = "LAYERFS_STAGE_POINT";
    /// The most a released call waits to see a stop the test sent.
    const STOP_SEEN: Duration = Duration::from_secs(30);

    /// Parks this process at `point` when the test named it (module docs).
    /// Public for the `layerfs` command's own point after its answer
    /// (`layerfs:Answered`, layerfs-cli `signals.rs`).
    pub fn reach(point: &str, stopped: &dyn Fn() -> bool) {
        let Some(path) = std::env::var_os(GATE_ENV) else {
            return;
        };
        if !std::env::var(POINT_ENV).is_ok_and(|named| named.split(',').any(|named| named == point))
        {
            return;
        }
        let Ok(mut gate) = UnixStream::connect(path) else {
            return;
        };
        if gate.write_all(format!("{point}\n").as_bytes()).is_err() {
            return;
        }
        let mut reply = [0u8; 1];
        if !matches!(gate.read(&mut reply), Ok(1)) || reply[0] != b'S' {
            return;
        }
        let until = Instant::now() + STOP_SEEN;
        while !stopped() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        let seen = if stopped() { b"s" } else { b"n" };
        let _ = gate.write_all(seen);
    }
}
