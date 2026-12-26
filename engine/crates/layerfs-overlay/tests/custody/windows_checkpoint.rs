//! The importer's terminator must end the authenticated body, including
//! when the reader has already fetched part or all of the trailing bytes.
use crate::support::fixture::Temp;
use layerfs_overlay::{OverlayError, WindowsImport};
use std::fs::{self, File};

#[test]
fn checkpoint_rejects_authenticated_trailing_bytes() {
    let temp = Temp::new();
    let path = temp.0.join("checkpoint");
    let authority = [0x33; 32];
    let key = blake3::derive_key("LayerFS WinFsp checkpoint v1", &authority);
    // Place the terminator before, at and after the 8 KiB read boundary.
    for length in [1u32, 8106, 8107, 8108, 16300, 65536] {
        let context = vec![7; length as usize];
        let mut body = b"LFSWCP01".to_vec();
        body.extend(length.to_le_bytes());
        body.extend_from_slice(&context);
        body.extend([5; 32]);
        // Active and installed generations, revision and the two row counts.
        for word in [1u64, 0, 0, 0, 0] {
            body.extend(word.to_le_bytes());
        }
        body.push(0);
        let end = body.len();
        for (extra, fill) in [
            (0, 0),
            (1, 0),
            (1, 17),
            (2, 0),
            (127, 1),
            (8191, 2),
            (8192, 0),
            (8193, 9),
            (262145, 8),
        ] {
            body.truncate(end);
            body.resize(end + extra, fill);
            let tag = blake3::keyed_hash(&key, &body);
            body.extend_from_slice(tag.as_bytes());
            fs::write(&path, &body).unwrap();
            let mut import =
                WindowsImport::open(File::open(&path).unwrap(), &context, &authority).unwrap();
            if extra == 0 {
                assert!(!import.read_batch().unwrap());
                assert!(!import.read_batch().unwrap());
            } else {
                assert!(
                    matches!(
                        import.read_batch(),
                        Err(OverlayError::Invalid("invalid Windows checkpoint"))
                    ),
                    "context={length} extra={extra} value={fill}"
                );
            }
        }
    }
}
