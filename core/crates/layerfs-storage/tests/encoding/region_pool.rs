//! Save pools shrink after bursts (F-043); read decoders survive between bursts (#1549).
use layerfs_storage::encoding::{
    regions::RegionPool, CodecProfile, CompressionWorkspace, DecompressionWorkspace,
    DECODE_WORKSPACE_BYTES,
};
use layerfs_storage::{StorageCapacities, StoragePolicy};

#[test]
fn one_user_at_a_time_reuses_one_region() {
    let pool = RegionPool::new();
    assert!(pool.borrow().is_none());
    pool.give_back(Some(vec![7; 4]));
    for _ in 0..3 {
        let region = pool.borrow().expect("the idle region");
        assert_eq!(region, [7; 4]);
        assert_eq!(pool.idle(), 0);
        pool.give_back(Some(region));
        assert_eq!(pool.idle(), 1);
    }
}

#[test]
fn a_burst_leaves_one_region_once_it_ends() {
    let processors = std::thread::available_parallelism().map_or(1, usize::from);
    let pool = RegionPool::new();
    for _ in 0..6 {
        assert!(pool.borrow().is_none());
    }
    // Five still borrow, one region has come back; then two, three. From the
    // fourth return the bound is what is still borrowed.
    for (returned, idle) in [1, 2, 3, 2, 1, 1].into_iter().enumerate() {
        pool.give_back(Some(vec![returned as u64; 4]));
        assert_eq!(pool.idle(), idle.min(processors), "return {returned}");
    }
}

#[test]
fn a_borrower_without_a_region_still_ends_its_borrow() {
    let pool = RegionPool::new();
    assert!(pool.borrow().is_none());
    assert!(pool.borrow().is_none());
    pool.give_back(None);
    assert_eq!(pool.idle(), 0);
    // Nobody else borrows now, so only one of the two returns is kept.
    pool.give_back(Some(vec![1; 4]));
    pool.give_back(Some(vec![2; 4]));
    assert_eq!(pool.idle(), 1);
}

/// Two waves of real decodes: the second uses every retained workspace without
/// reinitialization. Reading serially afterwards must not shrink the pool.
#[test]
fn read_decoders_survive_quiescence_up_to_the_cpu_bound() {
    let capacities = StorageCapacities::from_policy(StoragePolicy::new(1, 131_072, 8, 4)).unwrap();
    let profile = CodecProfile::whole_file(&capacities);
    let raw = [7_u8; 4_000];
    let frame = CompressionWorkspace::new()
        .unwrap()
        .compress(profile, &raw)
        .unwrap();
    let pool = RegionPool::<DecompressionWorkspace>::new();
    let processors = std::thread::available_parallelism().map_or(1, usize::from);
    let width = processors.min(6) + 1;
    let retained = processors.min(width);
    let read = || {
        let kept = pool.borrow();
        let mut decoder = kept.unwrap_or_else(|| DecompressionWorkspace::new().unwrap());
        assert_eq!(decoder.decompress(profile, &frame, raw.len()).unwrap(), raw);
        assert_eq!(decoder.workspace_bytes(), DECODE_WORKSPACE_BYTES);
        decoder
    };
    let burst: Vec<_> = (0..width).map(|_| read()).collect();
    assert_eq!(pool.idle(), 0);
    for decoder in burst {
        pool.give_back(Some(decoder));
    }
    assert_eq!(pool.idle(), retained);
    let second: Vec<_> = (0..retained)
        .map(|_| {
            let mut kept = pool.borrow().expect("read workspace survived the idle gap");
            assert_eq!(kept.decompress(profile, &frame, raw.len()).unwrap(), raw);
            kept
        })
        .collect();
    assert!(pool.borrow().is_none());
    pool.give_back(None);
    for decoder in second {
        pool.give_back(Some(decoder));
    }
    for _ in 0..3 {
        pool.give_back(Some(read()));
        assert_eq!(pool.idle(), retained);
    }
}
