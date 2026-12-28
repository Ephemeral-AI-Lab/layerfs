//! Narrow authenticated canonical-object provider.
//!
//! C1 never opens a database, a pack or a file. It asks its caller for canonical
//! bytes and receives them back; the provider contract is that returned bytes are
//! already authenticated against the requested identity. A batch is a real
//! grouped demand, not a loop of point calls, and it returns values in demand
//! order with exact cardinality.
//!
//! A demand may carry the caller's timing scope. The scope is optional by
//! construction: [`AuthenticatedObjects::read_canonical_batch`] stays the one
//! required method, and [`AuthenticatedObjects::read_canonical_batch_scoped`]
//! forwards to it by default. A provider that only serves bytes from memory
//! implements nothing extra; a provider whose demand performs real work of its own
//! overrides the scoped form, so that work is a named child of the caller's span
//! instead of being merged into the caller's own duration. The Store bridge in
//! `layerfs-storage` is exactly such a provider.
//!
//! A caller that checks an answer against the ids it asked for may instead
//! ask for [`VerifiedObject`]s: `read_verified_batch`,
//! `read_verified_batch_within` and `read_verified_each`. Their defaults
//! read the bytes and verify each against its id; a provider that already
//! hashes what it returns, as the Store bridge does, overrides them and
//! hands that result on, so the bytes are hashed once.
//!
//! A reader that keeps what it read, a cache above a provider, asks the
//! `read_canonical_shared_*` forms instead (#393). They answer the same
//! bytes as one reference-counted body, so a reader that finds an object
//! there takes a reference to it and copies nothing. Their defaults wrap
//! what the ordinary forms return; a provider that hands back fresh bytes
//! implements none of them.

use layerfs_telemetry::timer::TimingScope;

use std::cell::Cell;
use std::ops::Range;
use std::sync::Arc;

use crate::error::{ContentError, ContentResult};
use crate::object::{ObjectId, VerifiedObject};

/// A speculative error only becomes the operation's when traversal reaches it.
/// Dropping the closure abandons the guess without latching a Store failure.
pub type DeferredError = Box<dyn FnOnce() -> ContentError>;
/// A prefetched value or its deferred failure.
pub type AheadResult<T> = Result<T, DeferredError>;
/// Demanded bytes and one optional result per speculative position.
pub type AheadBatch = (Arc<Vec<u8>>, Vec<Option<AheadResult<Arc<Vec<u8>>>>>);

/// Defer a plain error from a reader without operation state.
pub fn deferred(error: ContentError) -> DeferredError {
    Box::new(move || error)
}

thread_local! {
    /// Objects hashed by a default verified-read fallback on this thread
    /// (when a provider did not override `read_verified_*` / `read_siblings_verified`).
    static DEFAULT_VERIFIED_FALLBACKS: Cell<u64> = const { Cell::new(0) };
}

/// Objects verified by a default verified-read fallback on the current thread.
pub fn default_verified_fallbacks() -> u64 {
    DEFAULT_VERIFIED_FALLBACKS.with(Cell::get)
}

/// Verifies one plain-byte answer in a default verified-read fallback and
/// records that fallback on the current thread.
pub fn verify_default_fallback(
    expected: ObjectId,
    bytes: Vec<u8>,
) -> ContentResult<VerifiedObject> {
    DEFAULT_VERIFIED_FALLBACKS.with(|count| count.set(count.get().saturating_add(1)));
    VerifiedObject::verify(expected, bytes)
}

/// A range of one canonical body, shared with every other holder of it
/// (#393): a reply keeps the bytes its object was read into, which the
/// provider's cache holds too, instead of a copy of the range.
#[derive(Clone, Debug)]
pub struct SharedSlice {
    body: Arc<Vec<u8>>,
    range: Range<usize>,
}

impl SharedSlice {
    /// `range` of `body`, or `None` when the range leaves the body.
    pub fn new(body: Arc<Vec<u8>>, range: Range<usize>) -> Option<Self> {
        body.get(range.clone())?;
        Some(Self { body, range })
    }

    /// The range's bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.body[self.range.clone()]
    }

    /// The whole body the range is a slice of.
    pub fn body(&self) -> &Arc<Vec<u8>> {
        &self.body
    }
}

impl From<Vec<u8>> for SharedSlice {
    fn from(body: Vec<u8>) -> Self {
        let end = body.len();
        Self {
            body: Arc::new(body),
            range: 0..end,
        }
    }
}

/// Reads authenticated canonical objects for a construction or a logical read.
///
/// Implementations must return the canonical object bytes whose identity is
/// `ids[index]`, in that order. Returning bytes that do not belong to the
/// requested identity is a contract violation; a provider that cannot establish
/// identity must return [`ContentError::IdentityMismatch`] instead. Absence is
/// reported as [`ContentError::MissingObject`] and nothing else: a provider
/// that holds state for the request but cannot serve it - corrupt storage, a
/// record outside this reader's visibility, a capacity refusal - reports
/// [`ContentError::ProviderFailure`] so the two classes stay distinguishable.
pub trait AuthenticatedObjects {
    /// Reads every requested object as one bounded grouped demand.
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>>;

    /// Reads every requested object under the caller's timing scope.
    ///
    /// `scope` is a planned node of the caller's operation tree. A provider that
    /// performs separable work starts it (`scope.run`) and nests its own children
    /// inside; the default implementation forwards to
    /// [`Self::read_canonical_batch`] and records nothing, which is the honest
    /// answer for a provider that only hands back bytes it already holds.
    fn read_canonical_batch_scoped(
        &self,
        ids: &[ObjectId],
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        let _ = scope;
        self.read_canonical_batch(ids)
    }

    /// Already authenticated bytes this owner retains, in request order.
    /// An absent entry is an ordinary cache miss. The answer performs no
    /// provider operation and charges no more than `bytes` canonical bytes.
    fn cached_canonical_batch(
        &self,
        ids: &[ObjectId],
        _bytes: usize,
    ) -> ContentResult<Vec<Option<Vec<u8>>>> {
        Ok(ids.iter().map(|_| None).collect())
    }

    /// Canonical lengths of `ids`, in request order with duplicates kept,
    /// from the provider's authoritative records and without fetching a
    /// body (#272); all or nothing. `None` is no answer: the provider keeps
    /// no lengths, or one of `ids` is absent or refused there, and a read of
    /// them meets that where it always did. An error is a failure of the
    /// lookup itself (its session, transport or bound) and is the caller's;
    /// it is never followed by a second attempt.
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        let _ = ids;
        Ok(None)
    }

    /// Locates `ids` in one bounded demand ahead of their reads, so that
    /// the reads that follow send no locate of their own (#355, a merge
    /// walk's window of directory listings). It reads and keeps no object
    /// bytes beyond what the provider's existing bounded caches keep, and
    /// it is advisory: a later read of any id answers exactly as it would
    /// without it. Its failure is the caller's, as a failed read's is, and
    /// is never followed by a second attempt. Default: nothing, the answer
    /// of a provider whose locate is a function call or that has none.
    fn prelocate(&self, ids: &[ObjectId]) -> ContentResult<()> {
        let _ = ids;
        Ok(())
    }

    /// [`Self::read_canonical_batch_scoped`] of objects whose canonical
    /// lengths add up to at most `bytes`, refused when they do not. A
    /// provider that knows its lengths before it fetches refuses there;
    /// this default checks what was returned.
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        let values = self.read_canonical_batch_scoped(ids, scope)?;
        within(values.iter().map(|value| value.len()), bytes)?;
        Ok(values)
    }

    /// [`Self::read_canonical_batch`] as bodies every reader of them shares
    /// (#393). A provider that keeps what it read overrides this and hands on
    /// its own body; the default wraps the body the read returned.
    fn read_canonical_shared_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        Ok(self
            .read_canonical_batch(ids)?
            .into_iter()
            .map(Arc::new)
            .collect())
    }

    /// [`Self::read_canonical_batch_scoped`] as [`Self::read_canonical_shared_batch`]
    /// gives the bodies.
    fn read_canonical_shared_batch_scoped(
        &self,
        ids: &[ObjectId],
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        Ok(self
            .read_canonical_batch_scoped(ids, scope)?
            .into_iter()
            .map(Arc::new)
            .collect())
    }

    /// [`Self::cached_canonical_batch`] as [`Self::read_canonical_shared_batch`]
    /// gives the bodies.
    fn cached_canonical_shared_batch(
        &self,
        ids: &[ObjectId],
        bytes: usize,
    ) -> ContentResult<Vec<Option<Arc<Vec<u8>>>>> {
        Ok(self
            .cached_canonical_batch(ids, bytes)?
            .into_iter()
            .map(|value| value.map(Arc::new))
            .collect())
    }

    /// [`Self::read_canonical_batch_within`] as [`Self::read_canonical_shared_batch`]
    /// gives the bodies.
    fn read_canonical_shared_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        let values = self.read_canonical_batch_within(ids, bytes, scope)?;
        Ok(values.into_iter().map(Arc::new).collect())
    }

    /// [`Self::read_canonical`] as [`Self::read_canonical_shared_batch`] gives
    /// the bodies.
    fn read_canonical_shared(&self, id: ObjectId) -> ContentResult<Arc<Vec<u8>>> {
        let mut values = self.read_canonical_shared_batch(std::slice::from_ref(&id))?;
        if values.len() != 1 {
            return Err(ContentError::BatchCardinality {
                requested: 1,
                returned: values.len(),
            });
        }
        values.pop().ok_or(ContentError::BatchCardinality {
            requested: 1,
            returned: 0,
        })
    }

    /// [`Self::read_canonical_scoped`] as [`Self::read_canonical_shared_batch_scoped`]
    /// gives the bodies.
    fn read_canonical_shared_scoped(
        &self,
        id: ObjectId,
        scope: TimingScope<'_>,
    ) -> ContentResult<Arc<Vec<u8>>> {
        let mut values =
            self.read_canonical_shared_batch_scoped(std::slice::from_ref(&id), scope)?;
        if values.len() != 1 {
            return Err(ContentError::BatchCardinality {
                requested: 1,
                returned: values.len(),
            });
        }
        values.pop().ok_or(ContentError::BatchCardinality {
            requested: 1,
            returned: 0,
        })
    }

    /// [`Self::read_canonical_batch`] as objects that carry the identity
    /// their bytes were hashed to ([`VerifiedObject`]), in demand order and
    /// with exact cardinality. The default verifies each answer against its
    /// id; a provider that already hashes what it returns overrides this and
    /// hands its own result on.
    fn read_verified_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<VerifiedObject>> {
        let values = self.read_canonical_batch(ids)?;
        verified(ids, values)
    }

    /// [`Self::read_canonical_batch_within`] as [`VerifiedObject`]s, as
    /// [`Self::read_verified_batch`] gives them.
    fn read_verified_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<VerifiedObject>> {
        let values = self.read_canonical_batch_within(ids, bytes, scope)?;
        verified(ids, values)
    }

    /// Reads one object; a point read is a one-ID batch.
    fn read_canonical(&self, id: ObjectId) -> ContentResult<Vec<u8>> {
        let mut values = self.read_canonical_batch(std::slice::from_ref(&id))?;
        if values.len() != 1 {
            return Err(ContentError::BatchCardinality {
                requested: 1,
                returned: values.len(),
            });
        }
        values.pop().ok_or(ContentError::BatchCardinality {
            requested: 1,
            returned: 0,
        })
    }

    /// Reads every requested object, each into its own result, in request
    /// order (#818 H5). A missing, mismatched or undecodable object is that
    /// object's error, so a caller that reads ahead (a window of versions)
    /// meets it only where it reaches that object, as it would reading the
    /// object alone. A failure the provider cannot tie to one object (its
    /// session, its transport, a demand over its bounds) fails the call.
    ///
    /// This default reads the objects one by one, each a point read, so each
    /// read's failure is its own object's; no object is read twice and no
    /// failed read is attempted again. A provider that serves the objects in
    /// one demand overrides it and says so in [`Self::reads_each_at_once`].
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        Ok(ids.iter().map(|id| self.read_canonical(*id)).collect())
    }

    /// [`Self::read_canonical_each`] as [`VerifiedObject`]s: one result per
    /// requested object, and an object whose bytes do not verify against its
    /// id is that object's own error, as its failed read is.
    fn read_verified_each(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<ContentResult<VerifiedObject>>> {
        let values = self.read_canonical_each(ids)?;
        if values.len() != ids.len() {
            return Err(ContentError::BatchCardinality {
                requested: ids.len(),
                returned: values.len(),
            });
        }
        Ok(values
            .into_iter()
            .zip(ids)
            .map(|(value, id)| value.and_then(|bytes| verify_default_fallback(*id, bytes)))
            .collect())
    }

    /// Whether [`Self::read_canonical_each`] serves its objects in one
    /// demand. The default reads them one by one: a caller batches across
    /// versions only where this is true.
    fn reads_each_at_once(&self) -> bool {
        false
    }

    /// Whether the reader can fetch a demand and a speculative tail together.
    /// A dedicated read-ahead port need not batch arbitrary per-object reads.
    fn batches_read_ahead(&self) -> bool {
        self.reads_each_at_once()
    }

    /// Reads `demanded` and, when [`Self::batches_read_ahead`] holds, warms
    /// speculative `ahead` objects in one demand without letting an ahead
    /// failure fail `demanded`.
    fn read_canonical_shared_ahead(
        &self,
        demanded: ObjectId,
        ahead: &[ObjectId],
    ) -> ContentResult<AheadBatch> {
        if ahead.is_empty() || !self.reads_each_at_once() {
            return Ok((
                self.read_canonical_shared(demanded)?,
                (0..ahead.len()).map(|_| None).collect(),
            ));
        }
        let mut ids = Vec::with_capacity(1 + ahead.len());
        ids.push(demanded);
        ids.extend_from_slice(ahead);
        let mut results = self.read_canonical_each(&ids)?.into_iter();
        let first = results.next().ok_or(ContentError::BatchCardinality {
            requested: ids.len(),
            returned: 0,
        })??;
        let rest: Vec<_> = results
            .map(|value| Some(value.map(Arc::new).map_err(deferred)))
            .collect();
        if rest.len() != ahead.len() {
            return Err(ContentError::BatchCardinality {
                requested: ids.len(),
                returned: 1 + rest.len(),
            });
        }
        Ok((Arc::new(first), rest))
    }

    /// Decoded pages this provider keeps for reuse (#364): a read that
    /// finds a page there skips its copy and decode, never a check that
    /// depends on where the page was found. None keeps nothing.
    fn decoded_pages(&self) -> Option<&crate::filesystem::tree::pages::decoded::DecodedPages> {
        None
    }

    /// Reads one object under the caller's timing scope.
    fn read_canonical_scoped(
        &self,
        id: ObjectId,
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<u8>> {
        let mut values = self.read_canonical_batch_scoped(std::slice::from_ref(&id), scope)?;
        if values.len() != 1 {
            return Err(ContentError::BatchCardinality {
                requested: 1,
                returned: values.len(),
            });
        }
        values.pop().ok_or(ContentError::BatchCardinality {
            requested: 1,
            returned: 0,
        })
    }
}

/// `values` as the verified objects of `ids`: one answer per id, each
/// checked against the id demanded for it.
fn verified(ids: &[ObjectId], values: Vec<Vec<u8>>) -> ContentResult<Vec<VerifiedObject>> {
    if values.len() != ids.len() {
        return Err(ContentError::BatchCardinality {
            requested: ids.len(),
            returned: values.len(),
        });
    }
    ids.iter()
        .zip(values)
        .map(|(id, bytes)| verify_default_fallback(*id, bytes))
        .collect()
}

/// Refuses values whose canonical bytes add up to more than `bytes`.
fn within(mut lengths: impl Iterator<Item = usize>, bytes: usize) -> ContentResult<()> {
    let total = lengths
        .try_fold(0_usize, |total, length| total.checked_add(length))
        .ok_or(ContentError::LengthOverflow)?;
    if total > bytes {
        return Err(ContentError::ObjectLimitExceeded {
            limit: bytes,
            actual: total,
        });
    }
    Ok(())
}

/// Canonical lengths of `ids` for a provider that knows some of them
/// (#272): `known` holds each id's own answer, in request order, and the
/// rest are asked of `ask` once, each distinct id once. `None` when `ask`
/// has no answer, as [`AuthenticatedObjects::canonical_lengths`] gives it.
pub fn lengths_known_or_asked(
    ids: &[ObjectId],
    known: Vec<Option<usize>>,
    ask: impl FnOnce(&[ObjectId]) -> ContentResult<Option<Vec<usize>>>,
) -> ContentResult<Option<Vec<usize>>> {
    if known.len() != ids.len() {
        return Err(ContentError::BatchCardinality {
            requested: ids.len(),
            returned: known.len(),
        });
    }
    let mut misses: Vec<ObjectId> = ids
        .iter()
        .zip(&known)
        .filter_map(|(id, length)| length.is_none().then_some(*id))
        .collect();
    misses.sort_unstable();
    misses.dedup();
    let mut asked = std::collections::HashMap::new();
    if !misses.is_empty() {
        let Some(lengths) = ask(&misses)? else {
            return Ok(None);
        };
        if lengths.len() != misses.len() {
            return Err(ContentError::BatchCardinality {
                requested: misses.len(),
                returned: lengths.len(),
            });
        }
        asked = misses.into_iter().zip(lengths).collect();
    }
    ids.iter()
        .zip(known)
        .map(|(id, length)| {
            length
                .or_else(|| asked.get(id).copied())
                .ok_or(ContentError::MissingObject)
        })
        .collect::<ContentResult<Vec<_>>>()
        .map(Some)
}
