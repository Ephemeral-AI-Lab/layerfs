//! The idle codec-region bound: one region is always kept for the next user
//! (F-043), spares only while others are still borrowing, and a burst leaves
//! one behind once it ends.
use layerfs_storage::encoding::regions::RegionPool;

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
