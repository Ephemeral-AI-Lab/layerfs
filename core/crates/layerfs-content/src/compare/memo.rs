//! A bounded memo of canonical objects for one comparison.
//!
//! A comparison looks up many serials and names, and every lookup descends its
//! B-tree from the root. Without a memo each descent re-reads the upper pages,
//! so a lookup costs one more read per level, and the levels grow with the tree.
//! The memo serves a page the comparison already read, so the shared upper
//! pages are read once and a lookup's own work is its leaf. The memo holds at
//! most [`MEMO_PAGES`] objects, in an [`ObjectLru`]. When full it evicts the
//! objects used least recently (#352 014.a1: emptying wholesale made a
//! comparison that touches more than [`MEMO_PAGES`] objects re-read every
//! upper page after each reset), never one the current demand uses.
//! The upper pages serve every descent, so they stay. It is a bound, not a
//! store, and a re-read after an eviction is still correct.

use std::cell::RefCell;

use layerfs_telemetry::timer::TimingScope;

use crate::error::{ContentError, ContentResult};
use crate::object::{lengths_known_or_asked, AuthenticatedObjects, ObjectId, ObjectLru};

/// Objects one comparison's memo holds before it evicts.
pub const MEMO_PAGES: usize = 256;

type Fetched = (ObjectId, ContentResult<Vec<u8>>);

/// A provider that serves repeated demands from memory.
pub struct Memo<'a> {
    inner: &'a dyn AuthenticatedObjects,
    /// The objects served; each demand that reads starts an epoch.
    pages: RefCell<ObjectLru<ObjectId, Vec<u8>>>,
}

impl<'a> Memo<'a> {
    /// A memo over `inner`, empty.
    pub fn new(inner: &'a dyn AuthenticatedObjects) -> Self {
        Self {
            inner,
            pages: RefCell::new(ObjectLru::new(MEMO_PAGES)),
        }
    }

    /// Reads those of `ids` the memo does not hold, each for itself in one
    /// demand, and holds them, for a caller that reads ahead: without a copy
    /// to answer with, and an object that fails is left to its own read.
    pub fn hold(&self, ids: &[ObjectId]) -> ContentResult<()> {
        let fetched = self.fetch_each(ids)?;
        self.pages.borrow_mut().begin();
        self.admit_each(ids, fetched);
        Ok(())
    }

    /// The `ids` not held, in id order, each with its bytes or its failure.
    fn fetch_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<Fetched>> {
        let mut misses = ids.to_vec();
        misses.retain(|id| self.pages.borrow().peek(id).is_none());
        misses.sort_unstable();
        misses.dedup();
        if misses.is_empty() {
            return Ok(Vec::new());
        }
        let values = self.inner.read_canonical_each(&misses)?;
        if values.len() != misses.len() {
            return Err(ContentError::BatchCardinality {
                requested: misses.len(),
                returned: values.len(),
            });
        }
        Ok(misses.into_iter().zip(values).collect())
    }

    /// Holds what was read of `fetched`, but nothing of more than
    /// [`MEMO_PAGES`]; the held ones of `ids` stay, as this demand uses them.
    fn admit_each(&self, ids: &[ObjectId], fetched: Vec<Fetched>) {
        let mut pages = self.pages.borrow_mut();
        for id in ids {
            pages.touch(id);
        }
        if fetched.len() <= MEMO_PAGES {
            let read = fetched.into_iter();
            pages.admit(
                read.filter_map(|(id, value)| Some((id, value.ok()?)))
                    .collect(),
            );
        }
    }

    /// Serves `ids` within `bytes` canonical bytes: hits from memory, the
    /// misses from `read` in one call, given what the hits left of `bytes`.
    /// A demand of more than [`MEMO_PAGES`] distinct misses is served but not
    /// held; one whose hits and misses together exceed it keeps its hits and
    /// holds its misses in id order up to the limit.
    fn serve(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        read: impl FnOnce(&[ObjectId], usize) -> ContentResult<Vec<Vec<u8>>>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        let mut held = 0_usize;
        let mut misses = Vec::new();
        {
            let pages = self.pages.borrow();
            for id in ids {
                match pages.peek(id) {
                    Some(value) => held = held.saturating_add(value.len()),
                    None => misses.push(*id),
                }
            }
        }
        let over = |actual| ContentError::ObjectLimitExceeded {
            limit: bytes,
            actual,
        };
        if held > bytes {
            return Err(over(held));
        }
        misses.sort_unstable();
        misses.dedup();
        let fetched: Vec<_> = if misses.is_empty() {
            Vec::new()
        } else {
            let values = read(&misses, bytes - held)?;
            if values.len() != misses.len() {
                return Err(ContentError::BatchCardinality {
                    requested: misses.len(),
                    returned: values.len(),
                });
            }
            misses.into_iter().zip(values).collect()
        };
        let mut pages = self.pages.borrow_mut();
        pages.begin();
        let missing = || ContentError::BatchCardinality {
            requested: ids.len(),
            returned: 0,
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let value = match fetched.binary_search_by_key(id, |(key, _)| *key) {
                Ok(at) => &fetched[at].1,
                Err(_) => pages.touch(id).ok_or_else(missing)?,
            };
            out.push(value.clone());
        }
        // A repeated miss is fetched once and counted again here.
        let total = out
            .iter()
            .fold(0_usize, |total, value| total.saturating_add(value.len()));
        if total > bytes {
            return Err(over(total));
        }
        if fetched.len() <= MEMO_PAGES {
            pages.admit(fetched);
        }
        Ok(out)
    }
}

impl AuthenticatedObjects for Memo<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.serve(ids, usize::MAX, |misses, _| {
            self.inner.read_canonical_batch(misses)
        })
    }

    /// Each object's own result: hits from memory, the misses in one demand.
    /// One that failed is not held, so a later demand reads it again.
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        let fetched = self.fetch_each(ids)?;
        self.pages.borrow_mut().begin();
        let out = (ids.iter())
            .map(
                |id| match fetched.binary_search_by_key(id, |(key, _)| *key) {
                    Ok(at) => fetched[at].1.clone(),
                    Err(_) => {
                        let mut pages = self.pages.borrow_mut();
                        pages.touch(id).cloned().ok_or(ContentError::MissingObject)
                    }
                },
            )
            .collect();
        self.admit_each(ids, fetched);
        Ok(out)
    }

    fn reads_each_at_once(&self) -> bool {
        self.inner.reads_each_at_once()
    }

    fn read_canonical_batch_scoped(
        &self,
        ids: &[ObjectId],
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.serve(ids, usize::MAX, |misses, _| {
            self.inner.read_canonical_batch_scoped(misses, scope)
        })
    }

    /// Held objects' lengths from memory; the rest asked of the provider
    /// in one lookup, `None` when it has no answer.
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        let known = {
            let pages = self.pages.borrow();
            ids.iter().map(|id| pages.peek(id).map(Vec::len)).collect()
        };
        lengths_known_or_asked(ids, known, |misses| self.inner.canonical_lengths(misses))
    }

    /// Hits count against `bytes`; the misses are read within what they
    /// left of it.
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.serve(ids, bytes, |misses, left| {
            self.inner.read_canonical_batch_within(misses, left, scope)
        })
    }
}
