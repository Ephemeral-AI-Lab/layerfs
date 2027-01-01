//! Complete-file construction: representation choice, frozen partitions, readback.

use crate::support;

use layerfs_content::file::cdc::{FastCdc, MAXIMUM_CHUNK_BYTES, MINIMUM_CHUNK_BYTES};
use layerfs_content::file::mapping::{decode_file_state, decode_node, ExtentNode};
use layerfs_content::{
    construct_bytes, ConstructionPolicy, ContentError, FileContent, ObjectRole, Representation,
};
use support::{disabled_scope, noise, patterned, read_back, MemoryStore};

const CUTOFF: usize = 131_072;

fn policy() -> ConstructionPolicy {
    ConstructionPolicy::frozen_default()
}

fn build(bytes: &[u8]) -> (MemoryStore, layerfs_content::ConstructedFile) {
    let mut store = MemoryStore::new();
    let constructed = disabled_scope(|scope| {
        construct_bytes(
            policy(),
            &policy().capacities(),
            bytes,
            &mut store,
            scope.child("content"),
        )
    })
    .expect("construction succeeds");
    (store, constructed)
}

#[test]
fn representation_boundaries_are_exact_and_exclusive() {
    assert_eq!(policy().representation(0), Representation::Empty);
    assert_eq!(policy().representation(1), Representation::WholeFile);
    assert_eq!(
        policy().representation(CUTOFF as u64 - 1),
        Representation::WholeFile
    );
    assert_eq!(
        policy().representation(CUTOFF as u64),
        Representation::Chunked
    );
    assert_eq!(
        policy().representation(CUTOFF as u64 + 1),
        Representation::Chunked
    );
}

#[test]
fn empty_file_uses_the_defined_file_state_form() {
    let (store, constructed) = build(&[]);
    assert_eq!(constructed.logical_len, 0);
    let canonical = store.canonical(constructed.root).expect("root stored");
    let state = decode_file_state(canonical).expect("file state");
    assert_eq!(state.logical_len, 0);
    assert_eq!(state.extent_count, 0);
    let leaf = store
        .canonical(state.mapping_root)
        .expect("empty mapping page stored");
    assert_eq!(
        decode_node(leaf).expect("empty leaf"),
        ExtentNode::Leaf {
            subtree_logical_bytes: 0,
            extents: Vec::new(),
        }
    );
    assert_eq!(
        store.roles(),
        vec![ObjectRole::ExtentLeaf, ObjectRole::FileState]
    );
    assert_eq!(
        read_back(&store, constructed.root).unwrap(),
        Vec::<u8>::new()
    );
}

#[test]
fn below_cutoff_uses_one_whole_file_object_and_reads_back_exactly() {
    for len in [
        1,
        2,
        MINIMUM_CHUNK_BYTES - 1,
        MINIMUM_CHUNK_BYTES,
        CUTOFF - 1,
    ] {
        let bytes = patterned(len);
        let (store, constructed) = build(&bytes);
        assert_eq!(constructed.logical_len, len as u64, "len={len}");
        assert_eq!(store.roles(), vec![ObjectRole::WholeFile], "len={len}");
        assert_eq!(store.len(), 1, "len={len}");
        let canonical = store.canonical(constructed.root).unwrap();
        assert_eq!(
            layerfs_content::file::classify(canonical).unwrap(),
            FileContent::WholeFile {
                logical_len: len as u64
            }
        );
        assert_eq!(
            read_back(&store, constructed.root).unwrap(),
            bytes,
            "len={len}"
        );
    }
}

#[test]
fn at_and_above_cutoff_uses_a_chunked_tree() {
    for len in [CUTOFF, CUTOFF + 1, CUTOFF * 3 + 7] {
        let bytes = noise(len);
        let (store, constructed) = build(&bytes);
        assert_eq!(constructed.logical_len, len as u64, "len={len}");
        assert!(store.roles().contains(&ObjectRole::FileState), "len={len}");
        assert!(store.roles().contains(&ObjectRole::Chunk), "len={len}");
        assert!(!store.roles().contains(&ObjectRole::WholeFile), "len={len}");
        assert_eq!(
            read_back(&store, constructed.root).unwrap(),
            bytes,
            "len={len}"
        );
    }
}

#[test]
fn chunks_respect_the_frozen_size_window() {
    let bytes = noise(CUTOFF * 4);
    let (store, _) = build(&bytes);
    let mut lengths = Vec::new();
    for (id, role) in store.order() {
        if *role != ObjectRole::Chunk {
            continue;
        }
        let canonical = store.canonical(*id).unwrap();
        lengths.push(canonical.len() - 9 - 4 - 8);
    }
    assert!(lengths.len() >= 16, "a 512 KiB input produces many chunks");
    let (last, rest) = lengths.split_last().expect("at least one chunk");
    assert!(rest.iter().all(|len| *len >= MINIMUM_CHUNK_BYTES));
    assert!(rest.iter().all(|len| *len <= MAXIMUM_CHUNK_BYTES));
    assert!(*last > 0 && *last <= MAXIMUM_CHUNK_BYTES);
}

#[test]
fn chunk_partition_is_frozen_for_the_reference_input() {
    let bytes = noise(100_000);
    let mut lengths = Vec::new();
    let counters = FastCdc::new()
        .scan(bytes.as_slice(), |chunk| {
            lengths.push(chunk.len());
            Ok(())
        })
        .unwrap();
    assert_eq!(lengths, [16_396, 17_093, 16_413, 20_273, 19_016, 10_809]);
    assert_eq!(counters.bytes_scanned, 100_000);
    assert_eq!(counters.chunks_emitted, 6);
}

#[test]
fn unsupported_policy_values_are_rejected_before_work() {
    // A cutoff outside the supported power-of-two range is rejected, as is a
    // depth beyond the documented maximum. The supported non-default values are
    // exercised by `policy_capacity`.
    for rejected in [
        ConstructionPolicy::new(1_048_577, 8, 4),
        ConstructionPolicy::new(65_536, 8, 4),
        ConstructionPolicy::new(196_608, 8, 4),
    ] {
        assert_eq!(
            rejected.validated(),
            Err(ContentError::UnsupportedPolicy {
                field: "small_file_threshold_bytes"
            })
        );
    }
    assert_eq!(
        ConstructionPolicy::new(CUTOFF as u64, 51, 4).validated(),
        Err(ContentError::UnsupportedPolicy {
            field: "whole_file_delta_max_depth"
        })
    );
    assert_eq!(
        ConstructionPolicy::new(CUTOFF as u64, 8, 51).validated(),
        Err(ContentError::UnsupportedPolicy {
            field: "chunk_delta_max_depth"
        })
    );
    // And each entry point refuses such a policy itself, before it does any work:
    // the README says an unsupported value fails "before work begins", which was
    // only true on the storage bridge. The body of this check is the same call the
    // entry point makes, so a caller that skips `validated()` cannot construct or
    // edit with a policy nobody accepted.
    let rejected = ConstructionPolicy::new(1_048_577, 8, 4);
    let capacities = ConstructionPolicy::frozen_default().capacities();
    let mut consumer = MemoryStore::new();
    let outcome = disabled_scope(|scope| {
        construct_bytes(
            rejected,
            &capacities,
            b"payload",
            &mut consumer,
            scope.child("content"),
        )
    });
    assert_eq!(
        outcome,
        Err(ContentError::UnsupportedPolicy {
            field: "small_file_threshold_bytes"
        }),
        "construction refuses an unsupported policy before emitting anything"
    );
    assert!(
        consumer.is_empty(),
        "a refused policy emits no object: {}",
        consumer.len()
    );
    assert!(policy().validated().is_ok());
}

#[test]
fn encode_whole_file_matches_independent_bytes_oracle_and_preserves_refusals() {
    use layerfs_content::file::{encode_whole_file, encode_whole_file_payload};
    use layerfs_content::object::encode_bytes_object;
    use layerfs_content::policy::WHOLE_FILE_CANONICAL_OVERHEAD;

    let independent_oracle = |bytes: &[u8]| -> Vec<u8> {
        let mut value = Vec::with_capacity(10 + bytes.len());
        value.extend_from_slice(b"LFS5SML\0");
        value.extend_from_slice(&1u16.to_be_bytes());
        value.extend_from_slice(bytes);
        encode_bytes_object(&value).expect("oracle encode_bytes_object succeeds")
    };

    let default_caps = policy().capacities();
    let max_policy = ConstructionPolicy::new(1_048_576, 8, 4);
    let max_caps = max_policy.capacities();

    // Byte-for-byte parity against both the independent encode_bytes_object oracle
    // and encode_whole_file_payload across boundary lengths (1, cutoff - 1, 1 MiB - 1).
    for (caps, len) in [
        (&default_caps, 1usize),
        (&default_caps, CUTOFF - 1),
        (&max_caps, 1_048_575usize),
    ] {
        let bytes = noise(len);
        let canonical = encode_whole_file(caps, &bytes).expect("encode_whole_file succeeds");
        assert!(canonical.capacity() >= canonical.len());
        assert_eq!(canonical, independent_oracle(&bytes), "oracle len={len}");
        assert_eq!(
            canonical,
            encode_whole_file_payload(&bytes).unwrap(),
            "payload helper len={len}"
        );
        assert_eq!(
            layerfs_content::file::classify(&canonical).unwrap(),
            FileContent::WholeFile {
                logical_len: len as u64
            }
        );
    }

    // Empty input and raw/canonical capacity refusals preserve exact error fields,
    // including the exact off-by-one canonical_limit boundary.
    assert_eq!(
        encode_whole_file(&default_caps, &[]),
        Err(ContentError::BoundedCapacityExceeded {
            what: "construction.whole_file",
            limit: default_caps.whole_file_raw_limit as u64,
            actual: 0,
        })
    );
    let over_raw = vec![0u8; default_caps.whole_file_raw_limit + 1];
    assert_eq!(
        encode_whole_file(&default_caps, &over_raw),
        Err(ContentError::BoundedCapacityExceeded {
            what: "construction.whole_file",
            limit: default_caps.whole_file_raw_limit as u64,
            actual: (default_caps.whole_file_raw_limit + 1) as u64,
        })
    );
    let mut exact_canonical = default_caps;
    exact_canonical.whole_file_canonical_limit = 32 + WHOLE_FILE_CANONICAL_OVERHEAD;
    assert!(encode_whole_file(&exact_canonical, &[0x5au8; 32]).is_ok());
    exact_canonical.whole_file_canonical_limit = 32 + WHOLE_FILE_CANONICAL_OVERHEAD - 1;
    assert_eq!(
        encode_whole_file(&exact_canonical, &[0x5au8; 32]),
        Err(ContentError::BoundedCapacityExceeded {
            what: "construction.whole_file_canonical",
            limit: (32 + WHOLE_FILE_CANONICAL_OVERHEAD - 1) as u64,
            actual: (32 + WHOLE_FILE_CANONICAL_OVERHEAD) as u64,
        })
    );

    // Randomized payloads across the default whole-file range match the independent
    // oracle and round-trip through construct_bytes cleanly.
    let mut seed = 0x1955_2027_u64;
    for _ in 0..32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let len = (seed as usize % (CUTOFF - 1)) + 1;
        let bytes = patterned(len);
        let canonical = encode_whole_file(&default_caps, &bytes).unwrap();
        assert_eq!(canonical, independent_oracle(&bytes));
        let (store, constructed) = build(&bytes);
        assert_eq!(
            store.canonical(constructed.root).unwrap(),
            canonical.as_slice()
        );
        assert_eq!(read_back(&store, constructed.root).unwrap(), bytes);
    }
}
