//! layerfs-project#287: an inode value a walk of the table checked is answered
//! again from the cache's inode memo, by every client of that cache, with no
//! page acquired; another table's value is never answered for it, and an
//! absent serial is walked each time.
use crate::common;
use layerfs_content::ContentError;
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient};
use std::sync::Arc;

const SERIALS: std::ops::RangeInclusive<u64> = 1..=9;

fn open(f: &common::Fixture, cache: &Arc<CanonicalCache>) -> BaseView {
    let client = CanonicalClient::with_cache(
        Arc::new(f.store.clone()),
        Some(Arc::new(f.store.clone())),
        cache.clone(),
    );
    BaseView::open(Arc::new(client), f.root, f.scope).unwrap()
}
/// Objects and decoded pages acquired from `cache` so far, hits and misses.
fn acquired(cache: &CanonicalCache) -> u64 {
    let work = cache.diagnostics().unwrap();
    work.cache_hits + work.cache_misses + work.decoded.hits + work.decoded.misses
}
/// Every serial's answer from a cache of its own.
fn answers(f: &common::Fixture) -> Vec<String> {
    let base = open(f, &Arc::new(CanonicalCache::new(1 << 20)));
    SERIALS
        .map(|serial| format!("{:?}", base.inode(serial)))
        .collect()
}

#[test]
fn a_checked_inode_value_is_answered_again_without_a_page() {
    let f = common::fixture_with(Vec::new());
    let expected = answers(&f);
    assert!(
        expected
            .iter()
            .filter(|answer| answer.starts_with("Ok"))
            .count()
            >= 5
    );
    let cache = Arc::new(CanonicalCache::new(1 << 20));
    let base = open(&f, &cache);
    let first: Vec<String> = SERIALS
        .map(|serial| format!("{:?}", base.inode(serial)))
        .collect();
    assert_eq!(first, expected);
    let present: Vec<u64> = SERIALS
        .filter(|serial| expected[(*serial - 1) as usize].starts_with("Ok"))
        .collect();
    // The same client, and a memory-only client of the same cache as an
    // owner job reads it: the same answers, and nothing acquired.
    let resident = base.with_client(Arc::new(CanonicalClient::resident(cache.clone())));
    let before = acquired(&cache);
    for view in [&base, &resident] {
        for serial in &present {
            let answer = format!("{:?}", view.inode(*serial));
            assert_eq!(answer, expected[(*serial - 1) as usize]);
        }
    }
    assert_eq!(acquired(&cache), before);
}

#[test]
fn an_absent_serial_is_walked_each_time() {
    let f = common::fixture_with(Vec::new());
    let cache = Arc::new(CanonicalCache::new(1 << 20));
    let base = open(&f, &cache);
    const ABSENT: u64 = 1_000_000;
    for _ in 0..2 {
        let before = acquired(&cache);
        assert!(matches!(
            base.inode(ABSENT),
            Err(ContentError::PathNotFound)
        ));
        assert!(acquired(&cache) > before);
    }
}

#[test]
fn two_tables_sharing_one_cache_keep_their_own_values() {
    let small = common::fixture_with(Vec::new());
    let large = common::fixture_with(vec![7; 300_000]);
    let (small_answers, large_answers) = (answers(&small), answers(&large));
    // Serial 8 is the file whose content differs between the two trees.
    assert_ne!(small_answers[7], large_answers[7]);
    let cache = Arc::new(CanonicalCache::new(1 << 20));
    let (a, b) = (open(&small, &cache), open(&large, &cache));
    for _ in 0..2 {
        for serial in SERIALS {
            let index = (serial - 1) as usize;
            assert_eq!(format!("{:?}", a.inode(serial)), small_answers[index]);
            assert_eq!(format!("{:?}", b.inode(serial)), large_answers[index]);
        }
    }
}

#[test]
fn a_small_allowance_keeps_no_inode_values() {
    let f = common::fixture_with(Vec::new());
    // Below one slot's share of the allowance: every read walks the table.
    let cache = Arc::new(CanonicalCache::new(4096));
    let base = open(&f, &cache);
    base.inode(1).unwrap();
    let before = acquired(&cache);
    base.inode(1).unwrap();
    assert!(acquired(&cache) > before);
}
