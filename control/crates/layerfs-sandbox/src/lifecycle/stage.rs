//! Existing Sandbox destruction gates. The normal build has no
//! environment reads, socket connection or wait at any stage.
#[cfg(not(feature = "sandbox-fault"))]
pub(crate) fn reach(_point: &str) {}

/// Park at a named step using the Store stage wire protocol.
#[cfg(feature = "sandbox-fault")]
pub(crate) fn reach(point: &str) {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    const GATE_ENV: &str = "LAYERFS_STAGE_GATE";
    const POINT_ENV: &str = "LAYERFS_STAGE_POINT";

    let Some(path) = std::env::var_os(GATE_ENV) else {
        return;
    };
    if !std::env::var(POINT_ENV).is_ok_and(|named| named.split(',').any(|named| named == point)) {
        return;
    }
    let Ok(mut gate) = UnixStream::connect(path) else {
        return;
    };
    if gate.write_all(format!("{point}\n").as_bytes()).is_err() {
        return;
    }
    let mut reply = [0u8; 1];
    let _ = gate.read(&mut reply);
}
