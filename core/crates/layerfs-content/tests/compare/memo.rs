//! A comparison's memo keeps the pages every lookup shares when more than
//! `MEMO_PAGES` distinct objects pass through it (#352 014.a1). It emptied
//! wholesale when full, so a range-14 checkpoint diff that touched more objects
//! than that re-read the B-trees' upper pages after every reset: 1,506 more
//! reader statements than with no bound (5,754 against 4,248).
use crate::support::disabled_scope;
use layerfs_content::compare::{Memo, MEMO_PAGES};
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use layerfs_telemetry::timer::TimingScope;
use std::cell::RefCell;
use std::collections::HashMap;

/// A provider that serves any id and counts every id it is asked for, and
/// each budget a budgeted read is given.
#[derive(Default)]
struct Counting {
    reads: RefCell<HashMap<ObjectId, usize>>,
    budgets: RefCell<Vec<usize>>,
}

impl AuthenticatedObjects for Counting {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let mut reads = self.reads.borrow_mut();
        Ok(ids
            .iter()
            .map(|id| {
                *reads.entry(*id).or_default() += 1;
                id.as_bytes().to_vec()
            })
            .collect())
    }

    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.budgets.borrow_mut().push(bytes);
        let actual = ids.len() * 32;
        if actual > bytes {
            return Err(ContentError::ObjectLimitExceeded {
                limit: bytes,
                actual,
            });
        }
        self.read_canonical_batch(ids)
    }
}

fn id(n: u64) -> ObjectId {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&n.to_le_bytes());
    bytes[31] = 1;
    ObjectId::from_bytes(&bytes).unwrap()
}

#[test]
fn shared_pages_are_read_once_past_the_bound_and_evicted_pages_are_read_again() {
    let provider = Counting::default();
    let memo = Memo::new(&provider);
    let (root, inner) = (id(u64::MAX), id(u64::MAX - 1));
    let leaves = 4 * MEMO_PAGES as u64;
    // Every lookup descends root -> inner -> its own leaf, one level per demand.
    for leaf in 0..leaves {
        for page in [root, inner, id(leaf)] {
            assert_eq!(memo.read_canonical(page).unwrap(), page.as_bytes().to_vec());
        }
    }
    let reads = provider.reads.borrow();
    assert_eq!(
        (reads[&root], reads[&inner]),
        (1, 1),
        "the upper pages were re-read past {MEMO_PAGES} objects"
    );
    assert!((0..leaves).all(|leaf| reads[&id(leaf)] == 1));
    drop(reads);
    // The first leaves were evicted to stay within the bound: served again,
    // from the provider, with the same bytes.
    assert_eq!(
        memo.read_canonical(id(0)).unwrap(),
        id(0).as_bytes().to_vec()
    );
    assert_eq!(provider.reads.borrow()[&id(0)], 2);
    // The most recent ones are still held.
    memo.read_canonical(id(leaves - 1)).unwrap();
    assert_eq!(provider.reads.borrow()[&id(leaves - 1)], 1);
}

/// `ids` through `memo` within `bytes`.
fn within(memo: &Memo<'_>, ids: &[ObjectId], bytes: usize) -> ContentResult<Vec<Vec<u8>>> {
    disabled_scope(|scope| memo.read_canonical_batch_within(ids, bytes, scope.child("read")))
}

/// A budgeted read counts the memo's hits against its budget and gives the
/// provider only what they left (#272): one held 32-byte page and one miss
/// fit 64 bytes but not 48, where the provider alone would have fit.
#[test]
fn a_budgeted_read_gives_the_provider_what_the_hits_left() {
    let provider = Counting::default();
    let memo = Memo::new(&provider);
    memo.read_canonical(id(1)).unwrap();
    assert!(matches!(
        within(&memo, &[id(1), id(2)], 48),
        Err(ContentError::ObjectLimitExceeded {
            limit: 16,
            actual: 32
        })
    ));
    // Hits alone past the budget are refused before the provider is asked.
    assert!(matches!(
        within(&memo, &[id(1)], 31),
        Err(ContentError::ObjectLimitExceeded {
            limit: 31,
            actual: 32
        })
    ));
    let out = within(&memo, &[id(1), id(2), id(1)], 96).unwrap();
    assert_eq!(out, [id(1), id(2), id(1)].map(|id| id.as_bytes().to_vec()));
    assert_eq!(*provider.budgets.borrow(), [16, 32]);
    // A repeated miss is fetched once and counted each time it is asked.
    assert!(matches!(
        within(&memo, &[id(3), id(3)], 48),
        Err(ContentError::ObjectLimitExceeded {
            limit: 48,
            actual: 64
        })
    ));
}
