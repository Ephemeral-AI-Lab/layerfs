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
