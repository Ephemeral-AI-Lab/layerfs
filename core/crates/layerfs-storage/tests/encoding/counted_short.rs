//! An object whose base selection counts below the cap, while it is at the cap
//! or past it, is stored whole and counted (#1477). The table of counts is given
//! a wrong one by hand: nothing in the product is known to make it wrong. Inode
//! leaves: `tests/save/leaves_counted_short.rs`.
use crate::{metadata::MemoryMetadata, support};
use layerfs_content::{
    file::mapping::encode_chunk_object, AdvisoryPredecessors, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{
    encoding::{
        delta::{
            candidates::Candidates,
            losing::LosingBases,
            read::ChainCounters,
            select::{select, ChainCost, DeltaCounters, DepthCache, SelectInput},
        },
        pool::PoolReader,
        CompressionWorkspace, DecompressionWorkspace, EncodedRecord, PackCache,
    },
    location::{ObjectLocation, SignatureRow, Source},
    save::SaveProfile,
    Storage, StorageCapacities, StoragePolicy, StorageResult,
};
use std::sync::Arc;

const CAP: u8 = 4;

/// The rows and packs of the Store.
struct Rows(Arc<MemoryMetadata>);
impl Source for Rows {
    fn ordered_dependencies(&self) -> bool {
        false
    }
    fn location(&self, id: ObjectId, _: i64) -> StorageResult<Option<ObjectLocation>> {
        Ok(self.0.state.lock().unwrap().objects.get(&id).copied())
    }
    fn pack_bytes(&self, id: i64) -> StorageResult<Vec<u8>> {
        Ok(self.0.state.lock().unwrap().packs[&id].body.to_vec())
    }
    fn inode_values(&self, _: &[u32]) -> StorageResult<Vec<[u8; 73]>> {
        unreachable!("no leaf is read")
    }
    fn signatures(&self) -> StorageResult<Vec<SignatureRow>> {
        Ok(Vec::new())
    }
    fn write_signatures(&self, _: &[SignatureRow]) -> StorageResult<usize> {
        unreachable!("a selection stores nothing")
    }
}

fn version(role: ObjectRole, at: usize) -> FinalizedObject {
    let mut raw = support::noise(8 * 1024);
    raw[at * 7] ^= 0x5a;
    let canonical = match role {
        ObjectRole::Chunk => encode_chunk_object(&raw).unwrap(),
        _ => support::assembled_small_object(&raw),
    };
    FinalizedObject::new(role, canonical).unwrap()
}

/// Selects a version on a base stored `depth` deep, of which the table says
/// `counted`, or nothing. Answers the record and the counts.
fn on_base(role: ObjectRole, depth: u8, counted: Option<u8>) -> (EncodedRecord, DeltaCounters) {
    let policy = StoragePolicy::new(1, 131_072, CAP, CAP);
    let metadata = Arc::new(MemoryMetadata::default());
    let deep = depth.max(CAP);
    metadata.state.lock().unwrap().policy = StoragePolicy::new(1, 131_072, deep, deep);
    let storage = Storage::new(metadata.clone()).unwrap();
    for at in 0..=usize::from(depth) {
        let mut object = version(role, at);
        if at > 0 {
            let below = AdvisoryPredecessors::explicit(version(role, at - 1).id()).unwrap();
            object = object.with_predecessors(below);
        }
        let save = storage.begin_save().unwrap();
        save.accept(object).unwrap();
        save.finish().unwrap();
    }
    let base = version(role, usize::from(depth)).id();
    let mut depths = DepthCache::new();
    if let Some(depth) = counted {
        let (canonical, encoded) = (8 * 1024, 8 * 1024);
        depths.record(
            base,
            ChainCost {
                depth,
                canonical,
                encoded,
            },
        );
    }
    let capacities = StorageCapacities::from_policy(policy).unwrap();
    let mut counters = DeltaCounters::default();
    let mut input = SelectInput {
        connection: &Rows(metadata),
        capacities: &capacities,
        candidates: &mut Candidates::new().unwrap(),
        depths: &mut depths,
        losing: &mut LosingBases::new(),
        packs: &mut PackCache::new(),
        pool: &mut PoolReader::new(),
        groups: &mut layerfs_storage::encoding::GroupCache::new(),
        decode: &mut DecompressionWorkspace::new().unwrap(),
        chain: &mut ChainCounters::default(),
        chain_total: &mut ChainCounters::default(),
        signature: None,
        full: None,
        counters: &mut counters,
        profile: &mut SaveProfile::default(),
    };
    let next = version(role, usize::from(depth) + 1);
    let mut encode = CompressionWorkspace::new().unwrap();
    let record = select(
        &mut input,
        next.id(),
        next.canonical(),
        role,
        &[base],
        &mut encode,
    )
    .unwrap();
    (record, counters)
}

#[test]
fn a_base_at_the_cap_or_past_it_that_was_counted_below_carries_nothing() {
    for role in [ObjectRole::WholeFile, ObjectRole::Chunk] {
        for depth in [CAP, CAP + 1, CAP + 2] {
            for counted in 0..CAP {
                let (record, counters) = on_base(role, depth, Some(counted));
                assert_eq!(counters.counted_short, 1, "{role:?} counted {counted}");
                assert_eq!((record.base, record.depth), (None, 0));
                // No trial: a chunk's base is not taken for one that keeps losing.
                assert_eq!((counters.trials, counters.full_losses), (0, 0));
            }
            // Counted as it is, or not counted before: the root is its base.
            for counted in [None, Some(depth)] {
                let (record, counters) = on_base(role, depth, counted);
                assert_eq!((record.depth, counters.counted_short), (1, 0));
            }
        }
    }
}

/// A chain every reader reads is used, also on a wrong count.
#[test]
fn a_base_below_the_cap_is_used_whatever_was_counted() {
    for role in [ObjectRole::WholeFile, ObjectRole::Chunk] {
        for depth in 0..CAP {
            for counted in (0..depth).map(Some).chain([None]) {
                let (record, counters) = on_base(role, depth, counted);
                assert_eq!(record.depth, counted.unwrap_or(depth) + 1, "{role:?}");
                assert_eq!(counters.counted_short, 0);
            }
        }
    }
}
