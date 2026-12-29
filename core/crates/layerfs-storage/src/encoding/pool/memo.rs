//! Authenticated chain elements one long-lived reader has already rebuilt.
//!
//! A pooled leaf or a program page stored as a delta is rebuilt from its
//! whole chain, base first. A reader that walks many versions of the same
//! page, as a mark does over every retained Commit, meets the same bases
//! again and again: a chain of depth `d` costs `d + 1` record reads, delta
//! applications and identity hashes for its root, and then `d` more for its
//! direct base, and so on. This memo keeps what a reconstruction already
//! rebuilt and authenticated, so a later chain stops at the first element
//! held here instead of walking to its end.
//!
//! What is held is exactly what the next element's delta is applied to: the
//! canonical page of a program role, or the physical body of a pooled leaf.
//! An entry is admitted only after the reader checked the element's canonical
//! bytes against the identity its locator states, and only when it and the
//! chain below it are the Store's own representation (`Source::settled`):
//! a body's ordinals and the facts below belong to that representation, which
//! never changes, while a writer's own unpublished copy may lose to another
//! writer's. So an entry answers for its identity for as long as it is held,
//! unless the asker has an unpublished copy of it (`Source::unpublished`).
//! With the bytes it keeps the chain facts a full walk would have measured
//! below the element (depth, canonical and record bytes, highest pack), so a
//! reconstruction that stops here enforces the same depth cap, work
//! allowances and visibility ceiling as one that walks on.
//!
//! Owner: the reader, and through it the reader's operation. Bound: the byte
//! limit the owner chose, in two generations; when the young one reaches half
//! the limit the old one is dropped. Release: with the reader.
use crate::error::{StorageError, StorageResult};
use layerfs_content::{ObjectId, ObjectRole, VerifiedObject};
use std::{collections::HashMap, sync::Arc};

/// What one held element is charged besides its bytes: its key, facts and
/// allocation headers.
const ENTRY_CHARGE: usize = 160;

/// What a held element keeps: a program page with the identity its bytes
/// were checked against, or a pooled leaf's physical body, which is not a
/// canonical object and has no identity of its own.
#[derive(Clone, Debug)]
pub(super) enum Element {
    /// The canonical page of a program role.
    Page(VerifiedObject),
    /// The physical body of a pooled inode leaf, shared with the chains
    /// rebuilt on it.
    Body(Arc<Vec<u8>>),
}

/// One rebuilt chain element and the chain below it.
#[derive(Clone, Debug)]
pub(super) struct Known {
    /// The role every element of the chain has.
    pub(super) role: ObjectRole,
    pub(super) element: Element,
    /// Dependency edges below this element.
    pub(super) depth: u8,
    /// Canonical bytes of the chain, this element included.
    pub(super) canonical: u64,
    /// Record bytes of the chain, this element included.
    pub(super) encoded: u64,
    /// The highest pack any element of the chain is stored in.
    pub(super) highest_pack: i64,
}

impl Known {
    /// The program page this element is.
    pub(super) fn page(self) -> StorageResult<VerifiedObject> {
        match self.element {
            Element::Page(page) => Ok(page),
            Element::Body(_) => Err(StorageError::Integrity("chain memo element")),
        }
    }

    /// The physical body this pooled leaf is.
    pub(super) fn body(self) -> StorageResult<Arc<Vec<u8>>> {
        match self.element {
            Element::Body(body) => Ok(body),
            Element::Page(_) => Err(StorageError::Integrity("chain memo element")),
        }
    }

    /// Bytes the memo keeps for this element.
    fn byte_len(&self) -> usize {
        match &self.element {
            Element::Page(page) => page.len() + ENTRY_CHARGE,
            Element::Body(body) => body.len() + ENTRY_CHARGE,
        }
    }
}

/// A byte-bounded memo of [`Known`] elements by identity.
#[derive(Debug)]
pub(crate) struct ChainMemo {
    young: HashMap<ObjectId, Known>,
    old: HashMap<ObjectId, Known>,
    young_bytes: usize,
    old_bytes: usize,
    limit: usize,
}

impl ChainMemo {
    /// A memo that holds about `limit` bytes of rebuilt elements at most.
    pub(super) fn new(limit: usize) -> Self {
        Self {
            young: HashMap::new(),
            old: HashMap::new(),
            young_bytes: 0,
            old_bytes: 0,
            limit,
        }
    }

    /// Bytes of the elements held now.
    pub(super) fn bytes(&self) -> usize {
        self.young_bytes + self.old_bytes
    }

    /// The held element `id` of `role`, when its whole chain is visible
    /// under `ceiling`.
    pub(super) fn get(&mut self, id: &ObjectId, role: ObjectRole, ceiling: i64) -> Option<Known> {
        let known = match self.young.get(id) {
            Some(known) => known,
            None => {
                // Used again: it moves to the young generation and outlives
                // the next drop of the old one.
                let known = self.leave_old(id)?;
                self.admit(*id, known);
                self.young.get(id)?
            }
        };
        (known.role == role && known.highest_pack <= ceiling).then(|| known.clone())
    }

    /// Whether `id` is held, in either generation. Asking does not count as
    /// a use: the element keeps its generation.
    pub(super) fn holds(&self, id: &ObjectId) -> bool {
        self.young.contains_key(id) || self.old.contains_key(id)
    }

    /// Keeps one element whose canonical identity the reader has checked.
    pub(super) fn insert(&mut self, id: ObjectId, known: Known) {
        if known.byte_len() > self.limit / 2 || self.young.contains_key(&id) {
            return;
        }
        self.leave_old(&id);
        self.admit(id, known);
    }

    fn leave_old(&mut self, id: &ObjectId) -> Option<Known> {
        let known = self.old.remove(id)?;
        self.old_bytes -= known.byte_len();
        Some(known)
    }

    fn admit(&mut self, id: ObjectId, known: Known) {
        if self.young_bytes + known.byte_len() > self.limit / 2 {
            self.old = std::mem::take(&mut self.young);
            self.old_bytes = std::mem::take(&mut self.young_bytes);
        }
        self.young_bytes += known.byte_len();
        self.young.insert(id, known);
    }
}
