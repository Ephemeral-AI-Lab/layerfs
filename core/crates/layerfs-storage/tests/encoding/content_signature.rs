//! The content signature is persisted (`content_signatures`): it may become
//! faster, never different, or the entries a Store holds stop matching.
use layerfs_storage::encoding::delta::candidates::signature;

/// What a signature is: the rolling hash of every 16-byte window to the base
/// 257, mixed; the eight smallest distinct ones, `u64::MAX` where none is left.
fn defined(raw: &[u8]) -> [u64; 8] {
    let mut hashes: Vec<u64> = raw
        .windows(16)
        .map(|window| {
            let mut value = window.iter().fold(0_u64, |hash, byte| {
                hash.wrapping_mul(257).wrapping_add(u64::from(*byte))
            });
            value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            value ^ (value >> 31)
        })
        .collect();
    hashes.sort_unstable();
    hashes.dedup();
    std::array::from_fn(|at| hashes.get(at).copied().unwrap_or(u64::MAX))
}

fn contents(length: usize) -> [Vec<u8>; 4] {
    let mut state = 0x1357_9bdf_u32.wrapping_add(length as u32);
    let mut noise = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    [
        (0..length).map(|_| noise() as u8).collect(),
        (0..length).map(|_| b'a' + (noise() % 5) as u8).collect(),
        (0..length).map(|at| (at % 3) as u8).collect(),
        vec![7; length],
    ]
}

#[test]
fn a_signature_is_the_eight_smallest_distinct_window_hashes() {
    // Every length around the first windows, then whole small files: the
    // windows are hashed in runs, and each length ends its runs elsewhere.
    for length in (0..200).chain([1_000, 4_095, 4_096, 4_097, 65_536, 131_072]) {
        for (kind, raw) in contents(length).iter().enumerate() {
            assert_eq!(signature(raw), defined(raw), "length {length} kind {kind}");
        }
    }
}

#[test]
fn a_signature_stored_by_an_earlier_version_still_matches() {
    let raw: Vec<u8> = (0..1_000_u32)
        .map(|at| (at.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    assert_eq!(
        signature(&raw),
        [
            10_449_328_778_592_289,
            25_355_844_242_237_704,
            57_198_565_002_818_245,
            84_670_935_526_317_212,
            135_351_361_936_358_693,
            137_353_503_751_221_422,
            138_383_706_180_312_431,
            138_555_651_314_379_942,
        ]
    );
}
