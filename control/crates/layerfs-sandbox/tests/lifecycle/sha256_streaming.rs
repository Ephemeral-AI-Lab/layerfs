use layerfs_protocol::daemon::DaemonBuild;
use layerfs_sandbox::route::place::runs;
use sha2::{Digest, Sha256};

#[test]
fn streaming_executable_sha256_matches_and_detects_late_chunk_edits() {
    let dir = std::env::temp_dir().join(format!("lfs-sha-stream-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("daemon-bin");

    // Larger than multiple 256 KiB read chunks to exercise the streaming loop cleanly.
    let mut payload = vec![0x5a_u8; 256 * 1024 * 3 + 137];
    for (idx, byte) in payload.iter_mut().enumerate() {
        *byte = (idx % 251) as u8;
    }
    std::fs::write(&file, &payload).unwrap();

    let expected: [u8; 32] = Sha256::digest(&payload).into();
    let build = DaemonBuild {
        stamp: "test".to_owned(),
        sha256: expected,
    };
    assert!(runs(&build, &file));
    // Second check hits the in-process metadata/digest cache.
    assert!(runs(&build, &file));

    // Mutate one byte past the 512 KiB mark and rewrite so size/mtime differ or bytes differ.
    payload[256 * 1024 * 2 + 19] ^= 0xff;
    payload.push(0x42);
    std::fs::write(&file, &payload).unwrap();
    assert!(!runs(&build, &file));

    let updated = DaemonBuild {
        stamp: "test".to_owned(),
        sha256: Sha256::digest(&payload).into(),
    };
    assert!(runs(&updated, &file));

    let _ = std::fs::remove_dir_all(&dir);
}
