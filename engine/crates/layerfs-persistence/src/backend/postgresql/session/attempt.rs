//! The per-attempt token behind `set_config('layerfs.attempt', …)` and the
//! token-checked statements of one transaction.
use std::sync::atomic::{AtomicU64, Ordering};

/// A token no other transaction of this process holds: the process, a
/// counter and the clock, hashed. It only tells this transaction from an
/// implicit one; it is not a secret.
pub(crate) fn nonce() -> String {
    attempt().to_hex()[..32].to_owned()
}

/// A fresh registration, even on a retry with the same operation ID.
pub(crate) fn generation() -> i64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&attempt().as_bytes()[..8]);
    match i64::from_le_bytes(bytes) {
        0 => 1,
        value => value,
    }
}

fn attempt() -> blake3::Hash {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layerfs/fused-commit/v1\0");
    hasher.update(&std::process::id().to_le_bytes());
    hasher.update(&NEXT.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    hasher.update(&now.to_le_bytes());
    hasher.finalize()
}
