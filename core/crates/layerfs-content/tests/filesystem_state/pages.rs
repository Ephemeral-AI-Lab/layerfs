//! The sorted engine at its boundaries: optional base, fill rules, tiny budgets.

use crate::support;

use layerfs_content::filesystem::name::path::PathName;
use layerfs_content::filesystem::tree::directory::read::lookup;
use layerfs_content::filesystem::tree::directory::update::{apply_bindings, empty_directory};
use layerfs_content::filesystem::{FilesystemObjects, MAXIMUM_SCRATCH_BYTES};
use layerfs_content::{ContentError, ContentResult, ObjectId};
use support::filesystem::{with_objects, TreeStore};

fn name(value: &str) -> PathName {
    PathName::new(value).expect("name")
}

fn build(entries: &[(usize, usize)]) -> (TreeStore, ObjectId) {
    let mut store = TreeStore::new();
    let root = with_objects(&mut store, |objects| {
        let mut base = empty_directory(objects)?;
        let changes = entries
            .iter()
            .map(|(index, serial)| Ok((name(&format!("entry-{index:05}")), Some(*serial as u64))));
        let mut none = |_: Option<u64>, _: Option<u64>| Ok(());
        base = apply_bindings(
            objects,
            Some(base),
            changes,
            MAXIMUM_SCRATCH_BYTES,
            &mut none,
        )?
        .0;
        Ok(base.0)
    })
    .expect("build");
    (store, root)
}

#[test]
fn initial_construction_needs_no_provisional_seed() {
    let mut store = TreeStore::new();
    let root = with_objects(&mut store, |objects| {
        let mut none = |_: Option<u64>, _: Option<u64>| Ok(());
        let (root, work) = apply_bindings(
            objects,
            None,
            (0..900)
                .map(|index| Ok((name(&format!("n{index:04}")), Some(index as u64 + 1))))
                .collect::<Vec<_>>()
                .into_iter(),
            MAXIMUM_SCRATCH_BYTES,
            &mut none,
        )?;
        assert_eq!(work.change_keys, 900);
        assert!(
            work.pages_read <= 1,
            "an optional base reads no stored page"
        );
        Ok(root.0)
    })
    .expect("initial build");
    assert!(store.len() >= 3, "a 900-entry directory is several pages");
    // No provisional empty seed survives: the base is the real result.
    assert!(store.canonical(root).is_some());
}

#[test]
fn a_genuinely_empty_directory_is_emitted_once() {
    let mut store = TreeStore::new();
    let root = with_objects(&mut store, empty_directory).expect("empty").0;
    assert_eq!(store.len(), 1);
    assert_eq!(store.order().len(), 1);
    let page = layerfs_content::filesystem::tree::directory::codec::decode_directory_page(
        store.canonical(root).expect("bytes"),
    )
    .expect("decode");
    assert_eq!(
        page,
        layerfs_content::filesystem::tree::directory::codec::DirectoryPage::Leaf {
            entries: Vec::new()
        }
    );
    // An update with no changes returns the same root without emitting anything.
    let mut store2 = TreeStore::new();
    let same = with_objects(&mut store2, |objects| {
        let mut none = |_: Option<u64>, _: Option<u64>| Ok(());
        Ok(apply_bindings(
            objects,
            Some(layerfs_content::filesystem::DirectoryRoot(root)),
            Vec::new().into_iter(),
            MAXIMUM_SCRATCH_BYTES,
            &mut none,
        )?
        .0
         .0)
    })
    .expect("no-op");
    assert_eq!(same, root);
    assert!(store2.is_empty(), "a no-op emits nothing at all");
}

#[test]
fn leaf_and_branch_boundaries_are_partitioned_canonically() {
    for count in [1_usize, 49, 50, 51, 99, 100, 101, 740, 741, 742, 1500] {
        let entries = (0..count)
            .map(|index| (index, index + 1))
            .collect::<Vec<_>>();
        let (store, root) = build(&entries);
        let mut after = None;
        let mut observed = Vec::new();
        loop {
            let reader = store.clone();
            let listed = layerfs_content::filesystem::tree::directory::read::list_after(
                &reader,
                layerfs_content::filesystem::DirectoryRoot(root),
                after.as_ref(),
                4096,
                200_000,
                &mut Default::default(),
            )
            .expect("list");
            observed.extend(
                listed
                    .entries
                    .iter()
                    .map(|(name, _)| name.as_str().to_owned()),
            );
            match listed.continuation {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(observed.len(), count, "count {count} reads back completely");
        assert!(
            observed.windows(2).all(|pair| pair[0] < pair[1]),
            "count {count} stays ordered"
        );
        // The root page is filled unless the whole tree is one page.
        let canonical = store.canonical(root).expect("root bytes");
        if count > 741 {
            let page = layerfs_content::filesystem::tree::directory::codec::decode_directory_page(
                canonical,
            )
            .expect("branch");
            assert!(matches!(
                page,
                layerfs_content::filesystem::tree::directory::codec::DirectoryPage::Branch { .. }
            ));
        }
    }
}

#[test]
fn an_unsorted_duplicate_or_repeating_change_is_refused_once() {
    for changes in [
        vec![(name("b"), Some(2_u64)), (name("a"), Some(1))],
        vec![(name("a"), Some(1)), (name("a"), Some(2))],
        vec![(name("a"), Some(1)), (name("a"), None)],
    ] {
        let mut store = TreeStore::new();
        let outcome = with_objects(&mut store, |objects| {
            let mut none = |_: Option<u64>, _: Option<u64>| Ok(());
            apply_bindings(
                objects,
                None,
                changes.clone().into_iter().map(Ok),
                MAXIMUM_SCRATCH_BYTES,
                &mut none,
            )
        });
        assert!(matches!(outcome, Err(ContentError::NonCanonicalOrdering)));
        assert!(store.is_empty(), "a refused merge emits nothing");
    }
}

#[test]
fn a_tiny_supported_budget_works_or_refuses_before_allocating() {
    let mut succeeded = false;
    for limit in [64_usize, 512, 4096, 65_536, MAXIMUM_SCRATCH_BYTES] {
        let mut store = TreeStore::new();
        let outcome = with_objects(&mut store, |objects| {
            let mut none = |_: Option<u64>, _: Option<u64>| Ok(());
            apply_bindings(
                objects,
                None,
                (0..40)
                    .map(|index| Ok((name(&format!("k{index:02}")), Some(index as u64 + 1))))
                    .collect::<Vec<_>>()
                    .into_iter(),
                limit,
                &mut none,
            )
        });
        match outcome {
            Ok(_) => succeeded = true,
            Err(error) => assert!(
                matches!(
                    error,
                    ContentError::ObjectLimitExceeded { .. }
                        | ContentError::ResourceUnavailable { .. }
                ),
                "{limit}: {error:?}"
            ),
        }
    }
    assert!(
        succeeded,
        "a supported budget must succeed for a small directory"
    );
}

#[test]
fn a_late_source_error_propagates_and_publishes_nothing() {
    // Both halves of the name are asserted: the source error is propagated
    // unchanged, and nothing is published - a merge whose source fails late
    // emits no object at all, so the sink stays empty.
    let base = TreeStore::new();
    let mut sink = TreeStore::new();
    let outcome = {
        let mut objects = FilesystemObjects::new(&base, &mut sink);
        let mut none = |_: Option<u64>, _: Option<u64>| Ok(());
        let mut rows = (0..50)
            .map(|index| Ok((name(&format!("k{index:02}")), Some(index as u64 + 1))))
            .collect::<Vec<ContentResult<_>>>()
            .into_iter();
        let mut source = Vec::new();
        for _ in 0..49 {
            source.push(rows.next().expect("row"));
        }
        source.push(Err(ContentError::Io));
        apply_bindings(
            &mut objects,
            None,
            source.into_iter(),
            MAXIMUM_SCRATCH_BYTES,
            &mut none,
        )
    };
    assert!(matches!(outcome, Err(ContentError::Io)));
    assert!(
        sink.is_empty(),
        "a failed merge publishes nothing, but {} objects were emitted",
        sink.len()
    );
    let _ = lookup;
}

/// Decodes a built tree and reports each level's `(page bytes, rows)` pairs.
fn partition(store: &TreeStore, root: ObjectId) -> Vec<Vec<usize>> {
    use layerfs_content::filesystem::tree::directory::codec::{
        decode_directory_page, DirectoryPage,
    };
    let mut shapes = Vec::new();
    let mut level = vec![root];
    while !level.is_empty() {
        let mut next = Vec::new();
        let mut row = Vec::new();
        for id in &level {
            let canonical = store.canonical(*id).expect("page");
            row.push(canonical.len());
            match decode_directory_page(canonical).expect("decode") {
                DirectoryPage::Leaf { entries, .. } => row.push(entries.len()),
                DirectoryPage::Branch { children, .. } => {
                    row.push(children.len());
                    for (_, child) in children {
                        next.push(child);
                    }
                }
            }
        }
        shapes.push(row);
        level = next;
    }
    shapes
}

#[test]
fn page_widths_running_total_matches_the_recorded_partition() {
    // P1-12 replaced the per-append width sum (O(k) per append, O(k^2) per page)
    // with a running total on the page. `Page::widths` is crate-private, so the
    // observable from here is what it feeds: the fill test and the split point,
    // i.e. the exact page partition. These two shapes are the recorded partition
    // of the same fixtures on the parent tree, so a running total that drifts by
    // one row-width moves a number here.
    for (count, expected) in [
        (
            740_usize,
            vec![vec![179, 3], vec![4118, 194, 4118, 194, 7436, 352]],
        ),
        (
            1_500,
            vec![
                vec![359, 7],
                vec![
                    4118, 194, 4118, 194, 4118, 194, 4118, 194, 4118, 194, 4118, 194, 7100, 336,
                ],
            ],
        ),
    ] {
        let entries = (0..count)
            .map(|index| (index, index + 1))
            .collect::<Vec<_>>();
        let (store, root) = build(&entries);
        assert_eq!(
            partition(&store, root),
            expected,
            "{count} entries must partition exactly as recorded"
        );
    }
}

/// Every serial of a directory of `count` names in name order, its leaf pages
/// 32 a demand: exactly as many demands as that takes, and not one less.
#[test]
fn all_serials_are_read_with_neighbouring_leaves_together() {
    use layerfs_content::filesystem::tree::directory::{list_after, visit_serials};
    use layerfs_content::filesystem::DirectoryRoot;
    // One page; one branch over some 50 leaves; and names of 255 bytes, whose
    // branches name so few leaves that there are several of them.
    for (count, wide, levels) in [(300_usize, false, 1), (10_000, false, 2), (3_000, true, 3)] {
        let mut store = TreeStore::new();
        let root = with_objects(&mut store, |objects| {
            let base = empty_directory(objects)?;
            let changes = (0..count).map(|index| {
                let short = format!("entry-{index:05}");
                let long = format!("{short}{}", "n".repeat(255 - short.len()));
                Ok((
                    name(if wide { &long } else { &short }),
                    Some(index as u64 + 1),
                ))
            });
            let mut none = |_: Option<u64>, _: Option<u64>| Ok(());
            let scratch = MAXIMUM_SCRATCH_BYTES;
            Ok(apply_bindings(objects, Some(base), changes, scratch, &mut none)?.0)
        })
        .expect("build");
        let root = DirectoryRoot(root.0);
        // `partition` reports a page as two numbers.
        let pages: Vec<usize> = partition(&store, root.0)
            .iter()
            .map(|level| level.len() / 2)
            .collect();
        assert_eq!(pages.len(), levels, "{count}");

        let walk = |demands: u64| {
            let reader = support::filesystem::FailingReader::new(&store, demands);
            let mut serials = Vec::new();
            visit_serials(&reader, root, |serial| {
                serials.push(serial);
                Ok(())
            })
            .map(|()| serials)
        };
        // Every branch page alone, and the leaves of all in groups of 32 that
        // a branch page can cut short.
        let above: usize = pages[..levels - 1].iter().sum();
        let least = (above + pages[levels - 1].div_ceil(32)) as u64;
        let demands = (1..).find(|demands| walk(*demands).is_ok()).unwrap();
        let cut = levels
            .checked_sub(2)
            .map_or(0, |level| pages[level] as u64 - 1);
        assert!(
            (least..=least + cut).contains(&demands),
            "{count}: {demands} demands for {pages:?}"
        );
        let limit = usize::MAX;
        let listed = list_after(&store, root, None, limit, limit, &mut Default::default());
        let listed: Vec<u64> = listed
            .expect("list")
            .entries
            .iter()
            .map(|(_, s)| *s)
            .collect();
        assert_eq!(listed.len(), count);
        assert!(walk(demands).unwrap() == listed, "{count}");
        assert!(matches!(
            walk(demands - 1),
            Err(ContentError::MissingObject)
        ));
    }
}

#[test]
fn list_after_bytes_ahead_matches_list_after_and_batches_missing_leaves() {
    use layerfs_content::filesystem::tree::directory::{
        list_after_bytes, list_after_bytes_ahead, DirectoryReadWork,
    };
    use layerfs_content::filesystem::tree::pages::decoded::{DecodedPages, DECODED_PAGE_BYTES};
    use layerfs_content::filesystem::DirectoryRoot;
    use layerfs_content::AuthenticatedObjects;
    use std::cell::Cell;

    struct CachedReader<'a> {
        store: &'a TreeStore,
        decoded: DecodedPages,
        batches: Cell<usize>,
        ids: Cell<usize>,
    }
    impl AuthenticatedObjects for CachedReader<'_> {
        fn decoded_pages(&self) -> Option<&DecodedPages> {
            Some(&self.decoded)
        }
        fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
            self.batches.set(self.batches.get() + 1);
            self.ids.set(self.ids.get() + ids.len());
            self.store.read_canonical_batch(ids)
        }
        fn read_canonical_each(
            &self,
            ids: &[ObjectId],
        ) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
            self.batches.set(self.batches.get() + 1);
            self.ids.set(self.ids.get() + ids.len());
            self.store.read_canonical_each(ids)
        }
        fn reads_each_at_once(&self) -> bool {
            true
        }
    }

    for (count, wide, levels) in [(200_usize, false, 1), (4_000, false, 2), (1_500, true, 3)] {
        let mut store = TreeStore::new();
        let root = with_objects(&mut store, |objects| {
            let base = empty_directory(objects)?;
            let changes = (0..count).map(|index| {
                let short = format!("entry-{index:05}");
                let long = format!("{short}{}", "n".repeat(255 - short.len()));
                Ok((
                    name(if wide { &long } else { &short }),
                    Some(index as u64 + 1),
                ))
            });
            let mut none = |_: Option<u64>, _: Option<u64>| Ok(());
            Ok(apply_bindings(
                objects,
                Some(base),
                changes,
                MAXIMUM_SCRATCH_BYTES,
                &mut none,
            )?
            .0)
        })
        .expect("build");
        let root = DirectoryRoot(root.0);
        let pages: Vec<usize> = partition(&store, root.0)
            .iter()
            .map(|level| level.len() / 2)
            .collect();
        assert_eq!(pages.len(), levels, "{count}");

        let reader = CachedReader {
            store: &store,
            decoded: DecodedPages::new(DECODED_PAGE_BYTES),
            batches: Cell::new(0),
            ids: Cell::new(0),
        };
        let mut after: Option<Vec<u8>> = None;
        let mut observed = Vec::new();
        loop {
            let listed = list_after_bytes_ahead(
                &reader,
                root,
                after.as_deref(),
                120,
                128 * 1024,
                &mut DirectoryReadWork::default(),
            )
            .expect("list ahead");
            observed.extend(listed.entries);
            match listed.continuation {
                Some(next) => after = Some(next.as_bytes().to_vec()),
                None => break,
            }
        }
        let expected = list_after_bytes(
            &store,
            root,
            None,
            usize::MAX,
            usize::MAX,
            &mut DirectoryReadWork::default(),
        )
        .expect("expected")
        .entries;
        assert_eq!(observed, expected, "{count}: exact entry match");

        let total_pages: usize = pages.iter().sum();
        assert_eq!(
            reader.ids.get(),
            total_pages,
            "{count}: every page read once"
        );
        let above: usize = pages[..levels - 1].iter().sum();
        let max_batches = above + pages[levels - 1].div_ceil(32) + above;
        assert!(
            reader.batches.get() <= max_batches,
            "{count}: {} batches for {pages:?} (max {max_batches})",
            reader.batches.get()
        );
        // Re-reading from already-cached leaves issues zero upstream demands.
        let before = reader.batches.get();
        let again = list_after_bytes_ahead(
            &reader,
            root,
            Some(b"entry-00010\xff"),
            50,
            64 * 1024,
            &mut DirectoryReadWork::default(),
        )
        .expect("cached binary cursor");
        assert_eq!(
            reader.batches.get(),
            before,
            "{count}: cached hit does 0 I/O"
        );
        assert_eq!(again.entries.len(), 50);
        assert_eq!(again.entries[0].0.as_str()[..11], *"entry-00011");
    }
}

#[test]
fn list_after_bytes_ahead_isolates_missing_speculative_leaf_without_retry() {
    use layerfs_content::filesystem::tree::directory::codec::{
        decode_directory_page, DirectoryPage,
    };
    use layerfs_content::filesystem::tree::directory::{
        list_after_bytes, list_after_bytes_ahead, DirectoryReadWork,
    };
    use layerfs_content::filesystem::tree::pages::decoded::{DecodedPages, DECODED_PAGE_BYTES};
    use layerfs_content::filesystem::DirectoryRoot;
    use layerfs_content::AuthenticatedObjects;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    let entries: Vec<(usize, usize)> = (0..4_000).map(|i| (i, i + 1)).collect();
    let (store, root_id) = build(&entries);
    let root = DirectoryRoot(root_id);
    let DirectoryPage::Branch { children, .. } =
        decode_directory_page(store.canonical(root_id).expect("root")).expect("decode root")
    else {
        panic!("expected multi-leaf branch");
    };
    assert!(children.len() >= 10);
    // Drop the leaf right after the one holding `entry-00500` so a 10-entry
    // read stays in the readable leaf while a 400-entry read spans into it.
    let start_leaf = children
        .iter()
        .position(|(max_key, _)| max_key.as_str() > "entry-00500")
        .expect("leaf");
    let blocked_leaf = children[start_leaf + 1].1;

    struct FaultReader<'a> {
        store: &'a TreeStore,
        decoded: DecodedPages,
        blocked: ObjectId,
        counts: RefCell<BTreeMap<ObjectId, usize>>,
    }
    impl AuthenticatedObjects for FaultReader<'_> {
        fn decoded_pages(&self) -> Option<&DecodedPages> {
            Some(&self.decoded)
        }
        fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
            let mut counts = self.counts.borrow_mut();
            for &id in ids {
                *counts.entry(id).or_default() += 1;
            }
            drop(counts);
            if ids.contains(&self.blocked) {
                return Err(ContentError::MissingObject);
            }
            self.store.read_canonical_batch(ids)
        }
        fn read_canonical_each(
            &self,
            ids: &[ObjectId],
        ) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
            let mut counts = self.counts.borrow_mut();
            for &id in ids {
                *counts.entry(id).or_default() += 1;
            }
            drop(counts);
            Ok(ids
                .iter()
                .map(|&id| {
                    if id == self.blocked {
                        Err(ContentError::MissingObject)
                    } else {
                        self.store.read_canonical(id)
                    }
                })
                .collect())
        }
        fn reads_each_at_once(&self) -> bool {
            true
        }
    }

    let expected = list_after_bytes(
        &store,
        root,
        Some(b"entry-00500"),
        10,
        64 * 1024,
        &mut DirectoryReadWork::default(),
    )
    .expect("plain list");

    // 1. Short window (max_entries = 1) does not touch speculative leaves.
    let reader_short = FaultReader {
        store: &store,
        decoded: DecodedPages::new(DECODED_PAGE_BYTES),
        blocked: blocked_leaf,
        counts: RefCell::new(BTreeMap::new()),
    };
    let one = list_after_bytes_ahead(
        &reader_short,
        root,
        Some(b"entry-00500"),
        1,
        64 * 1024,
        &mut DirectoryReadWork::default(),
    )
    .expect("short list");
    assert_eq!(one.entries.len(), 1);
    assert_eq!(one.entries[0], expected.entries[0]);
    assert!(
        !reader_short.counts.borrow().contains_key(&blocked_leaf),
        "short read must not request speculative leaves"
    );

    // 2. Normal window stays within readable leaf; missing speculative leaf
    //    does not fail the page and is requested at most once.
    let reader_ok = FaultReader {
        store: &store,
        decoded: DecodedPages::new(DECODED_PAGE_BYTES),
        blocked: blocked_leaf,
        counts: RefCell::new(BTreeMap::new()),
    };
    let page = list_after_bytes_ahead(
        &reader_ok,
        root,
        Some(b"entry-00500"),
        10,
        64 * 1024,
        &mut DirectoryReadWork::default(),
    )
    .expect("speculative leaf failure must not fail readable page");
    assert_eq!(page.entries, expected.entries);
    assert_eq!(
        reader_ok.counts.borrow().get(&blocked_leaf).copied(),
        Some(1)
    );

    // 3. When a single call's window genuinely reaches the missing leaf, it
    //    fails with MissingObject and never retries that leaf.
    let reader_span = FaultReader {
        store: &store,
        decoded: DecodedPages::new(DECODED_PAGE_BYTES),
        blocked: blocked_leaf,
        counts: RefCell::new(BTreeMap::new()),
    };
    let err = list_after_bytes_ahead(
        &reader_span,
        root,
        Some(b"entry-00500"),
        400,
        128 * 1024,
        &mut DirectoryReadWork::default(),
    );
    assert!(matches!(err, Err(ContentError::MissingObject)));
    assert_eq!(
        reader_span.counts.borrow().get(&blocked_leaf).copied(),
        Some(1),
        "failed speculative leaf must not be retried when reached"
    );

    // A full walk demands the whole group. The same missing leaf now
    // fails the demand before any callback, even on the first page.
    let full = FaultReader {
        store: &store,
        decoded: DecodedPages::new(DECODED_PAGE_BYTES),
        blocked: blocked_leaf,
        counts: RefCell::new(BTreeMap::new()),
    };
    let err = layerfs_content::filesystem::tree::directory::visit_serials(&full, root, |_| {
        panic!("a failed demand must deliver no rows")
    });
    assert!(matches!(err, Err(ContentError::MissingObject)));
    assert_eq!(full.counts.borrow().get(&blocked_leaf).copied(), Some(1));
}
