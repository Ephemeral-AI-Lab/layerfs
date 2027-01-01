//! Bounded atomic physical persistence; one transaction attempt per operation.

use super::{ObjectKey, PackRange, PackReadPlan, PersistedPack, PersistedPackRead};
use crate::location::{
    InodeValueRow, LocatedChains, LocatedObject, ObjectLocation, PackDomain, PackInfo, SignatureRow,
};
use crate::policy::StoragePolicy;
use layerfs_content::ObjectId;
use std::{fmt, sync::Arc};

/// Requested allocation block. A zero count requests no allocation of that kind.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Reserve {
    /// Number of consecutive pack ids.
    pub packs: usize,
    /// Number of consecutive pooled ordinals.
    pub ordinals: usize,
}

/// Allocated blocks; never infer a reservation from an unacknowledged response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reserved {
    /// First pack id, positive when packs were requested.
    pub first_pack_id: i64,
    /// First ordinal, positive when ordinals were requested.
    pub first_ordinal: u32,
}

/// Immutable pack registration; all domains carry a body.
///
/// The digest is computed once, when Storage seals the pack: [`Self::seal`]
/// is the only constructor and hashes the body it is given. Private fields
/// keep the descriptor bound to those exact bytes, so Persistence trusts
/// `info().key` and does not hash the body again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishedPack {
    info: PackInfo,
    body: Arc<Vec<u8>>,
}
impl PublishedPack {
    /// Seals `body` as pack `pack_id` in `domain`: its length and SHA-256.
    pub fn seal(pack_id: i64, domain: PackDomain, body: Arc<Vec<u8>>) -> Self {
        let info = PackInfo {
            pack_id,
            domain,
            key: ObjectKey::for_bytes(&body),
            length: body.len(),
        };
        Self { info, body }
    }
    /// Digest, size and routing domain of [`Self::body`].
    pub const fn info(&self) -> PackInfo {
        self.info
    }
    /// Complete immutable bytes, acknowledged atomically with locators.
    pub fn body(&self) -> &Arc<Vec<u8>> {
        &self.body
    }
}

/// Whole encoded groups of one pack (#758): sorted, disjoint ranges that each
/// cover complete groups, or no ranges for the whole pack.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupRead {
    /// The pack, as a locate or chain locate named it.
    pub pack: PackInfo,
    /// Requested extents; empty asks for the whole pack.
    pub ranges: Vec<PackRange>,
    /// The reader takes what is there, for it also asks for groups it does not
    /// need: [`PackPersistence::read_groups`] answers a range that reaches past
    /// the end of the stored body as far as it goes, where it otherwise fails
    /// as `Malformed`, and the reader compares the lengths. A whole pack is
    /// complete or fails all the same, and so is each pack of a classified
    /// reply.
    pub short: bool,
}

/// One [`GroupRead`]'s bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GroupReadAnswer {
    /// The complete pack, length and SHA-256 checked.
    Whole(PersistedPack),
    /// The bytes of each requested range, in request order, short only as
    /// [`GroupRead::short`] says. Unauthenticated until the objects rebuilt
    /// from them pass their id hash.
    Ranges(Vec<Vec<u8>>),
}

/// The groups of one chunk pack that a read's locate reply carries
/// ([`PackPersistence::locate_chains_with_all_packs`]).
#[derive(Clone, Debug)]
pub struct LocatedGroups {
    /// The pack, as its rows name it.
    pub pack: PackInfo,
    /// The pack's header and group directory.
    pub directory: Vec<u8>,
    /// Where `bytes` starts in the pack.
    pub offset: usize,
    /// Whole encoded groups, one after another. Unauthenticated until the
    /// objects rebuilt from them pass their id hash.
    pub bytes: Vec<u8>,
}

/// A read that takes the chunk groups its locate can carry.
pub struct GroupTaker<'a> {
    /// The chunk groups the read's cache holds, as (pack, group) in order:
    /// none of them is sent.
    pub held: &'a [(i64, usize)],
    /// The groups that came, one entry a pack; nothing in it counts when the
    /// call fails.
    pub groups: &'a mut Vec<LocatedGroups>,
}

/// One atomic batch, closed under direct references before this call.
#[derive(Clone, Debug, Default)]
pub struct Publication {
    /// Sealed packs, with complete bodies for both domains.
    pub packs: Vec<PublishedPack>,
    /// Insert-if-absent locators; the first writer wins.
    pub objects: Vec<ObjectLocation>,
    /// Beside each of `objects`: where the Save found the record's base when it
    /// packed the record. PostgreSQL refuses the batch where it has the base
    /// elsewhere; `None`, or no entry, is not compared. SQLite compares neither
    /// this nor `depths` (#1439).
    pub bases: Vec<Option<BasePlace>>,
    /// Beside each of `objects`: the delta records from it down to its chain's
    /// FULL record, as the Save counted them; 0 for a FULL record. PostgreSQL
    /// refuses the batch where one is past the Store's own cap (#1439), so a
    /// Save that counted right and let the record through all the same, with
    /// another cap for example, stores nothing. A count that is itself too
    /// small passes: the provider does not count again. No entry is not checked.
    pub depths: Vec<u8>,
    /// New inode values, each under an ordinal of this Save's reserved block.
    pub inode_values: Vec<InodeValueRow>,
    /// Advisory signature-ring changes published with their objects.
    pub signatures: Vec<SignatureRow>,
    /// Unused tail to release, as first ordinal and count.
    pub release_ordinals: Option<(u32, usize)>,
}

/// The pack, group and record a delta's base was read from.
pub type BasePlace = (i64, usize, usize);

/// First-wins race result after successful atomic registration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Published {
    /// Objects whose locator was already present; C2 must compare their bytes.
    pub lost: Vec<ObjectId>,
}

/// Reads bytes of one pack at an offset.
pub type ReadAt<'a> = dyn FnMut(usize, &mut [u8]) -> Result<(), PersistenceError> + 'a;
/// A pack at its position, or why it cannot be had ([`PackPersistence::visit_packs`]).
pub type VisitPack<'a> =
    dyn FnMut(usize, Result<(usize, &mut ReadAt<'_>), PersistenceError>) -> bool + 'a;

/// One attempted metadata operation's outcome.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PersistenceError {
    /// The write lock or session is held; no write effect occurred.
    Busy,
    /// Selected engine is unavailable; no fallback is attempted.
    BackendUnavailable,
    /// Required persisted state is absent.
    Missing,
    /// The provider definitely refused the operation.
    Refused {
        /// Explicit backend refusal class.
        status: String,
    },
    /// A response violates the port's grammar or bounds.
    Malformed,
    /// Acknowledgement or the transaction's outcome is unknown.
    Uncertain,
}
impl fmt::Display for PersistenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pack persistence: {self:?}")
    }
}
impl std::error::Error for PersistenceError {}

/// Waits for the previous wave's answer ([`PackPersistence::publish_captured_after`]):
/// `Ok` once it committed (or with none), refused `Cancelled` otherwise.
pub fn previous_committed(
    after: Option<std::sync::mpsc::Receiver<bool>>,
) -> Result<(), PersistenceError> {
    match after.map(|after| after.recv()) {
        None | Some(Ok(true)) => Ok(()),
        Some(_) => Err(PersistenceError::Refused {
            status: "Cancelled".to_owned(),
        }),
    }
}

/// Committed immutable physical storage. Each call is one attempt, with no recovery loop.
pub trait PackPersistence: Send + Sync {
    /// Reads the persisted profile once per C2 handle.
    fn policy(&self) -> Result<StoragePolicy, PersistenceError>;
    /// Locates at most READ_OBJECT_LIMIT distinct ids; absence is omitted.
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError>;
    /// Locates `roots` like [`Self::locate`] and, for each located delta root
    /// whose chain the provider records, returns its members and, where it
    /// has them, the directories of the packs rows and members name, in one
    /// provider call. The reader calls it for every locate wave. Default:
    /// `locate` and no chains.
    fn locate_chains(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
    ) -> Result<(), PersistenceError> {
        chains.chains.clear();
        chains.directories.clear();
        self.locate(roots, rows)
    }
    /// A chain locate for a Save's canonical body demand. Providers may also
    /// return whole eligible metadata packs, omitting the supplied resident
    /// pack IDs and returning at most PACK_LIMIT total body bytes. Providers
    /// without the combined query return just the usual location results.
    fn locate_chains_with_packs(
        &self,
        roots: &[ObjectId],
        _resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        bodies.clear();
        self.locate_chains(roots, rows, chains)
    }
    /// A chain locate for ordinary reads (#274 WS4B) that may also return
    /// whole bounded metadata packs (<= PACK_LIMIT) and, for a read that
    /// takes them, the groups the located FULL chunks lie in (`groups`), at
    /// most one run of groups a pack and `located_group_bytes` in all. It
    /// omits resident pack IDs and the groups the read holds. Default
    /// delegates to `locate_chains`.
    fn locate_chains_with_all_packs(
        &self,
        roots: &[ObjectId],
        _resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
        _groups: Option<GroupTaker<'_>>,
    ) -> Result<(), PersistenceError> {
        bodies.clear();
        self.locate_chains(roots, rows, chains)
    }
    /// [`Self::locate_chains`] for a per-object demand (#818 H5): a located
    /// root whose pack row is gone goes to `unpacked` (that id's failure)
    /// instead of failing the call; every other row and chain is answered as
    /// `locate_chains` answers it. Default: `locate_chains`, reporting none.
    fn locate_chains_each(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        unpacked: &mut Vec<ObjectId>,
    ) -> Result<(), PersistenceError> {
        unpacked.clear();
        self.locate_chains(roots, rows, chains)
    }
    /// Whole encoded groups of several packs, one answer per read in request
    /// order, at most DEPENDENCY_PACK_CACHE_BYTES requested in all. `Ranges`
    /// answers are unauthenticated physical units, as `read_scoped_pack`
    /// returns. Default: `read_packs` on the packs, answered `Whole`, one
    /// call per cache bound of whole packs.
    fn read_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        let mut rest = reads;
        while !rest.is_empty() {
            // `read_packs` takes whole packs within one cache bound per call.
            let mut bytes = 0;
            let take = rest
                .iter()
                .take_while(|read| {
                    bytes += read.pack.length;
                    bytes <= crate::policy::DEPENDENCY_PACK_CACHE_BYTES
                })
                .count()
                .max(1);
            let ids: Vec<i64> = rest[..take].iter().map(|read| read.pack.pack_id).collect();
            let mut packs = Vec::new();
            self.read_packs(&ids, &mut packs)?;
            out.extend(packs.into_iter().map(GroupReadAnswer::Whole));
            rest = &rest[take..];
        }
        Ok(())
    }
    /// The same group demand, at most GROUP_READ_BYTES requested in all: a
    /// Save asks for two pages of its bases at once (#433). A missing or
    /// malformed body is reported for the particular pack that failed. Transport and invalid reply
    /// framing fail the whole call. A provider without classified replies
    /// returns its original call-level result, which cannot soften a hint.
    fn read_groups_classified(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        let mut answers = Vec::new();
        self.read_groups(reads, &mut answers)?;
        out.extend(answers.into_iter().map(Ok));
        Ok(())
    }
    /// Reads complete packs totalling at most DEPENDENCY_PACK_CACHE_BYTES,
    /// or one separately bounded singleton up to SINGLETON_PACK_LIMIT.
    /// Results use `PersistedPack::authenticate`: length/digest verified once,
    /// immutable across this boundary. C2 retains framing/binding checks.
    fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>)
        -> Result<(), PersistenceError>;
    /// Acquires one immutable pack with storage-owned range planning. Complete
    /// SHA256 authentication is mandatory even when only selected bytes return.
    /// Unsupported providers fail explicitly, with no error-driven whole fallback.
    fn read_pack_selection(
        &self,
        _id: i64,
        _plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        Err(PersistenceError::BackendUnavailable)
    }
    /// Localized physical acquisition for canonical consumers. Returned units do
    /// not assert whole-pack integrity; every used canonical object/dependency
    /// or catalogue value must be authenticated by storage before use/return.
    /// Complete pack audits continue through read_packs/read_pack_selection.
    fn read_scoped_pack(
        &self,
        _id: i64,
        _plan: &mut dyn PackReadPlan,
    ) -> Result<super::AcquiredPackRead, PersistenceError> {
        Err(PersistenceError::BackendUnavailable)
    }
    /// [`Self::locate`] without the packs' descriptors, for a scan window,
    /// which reads records by offset and checks no pack (layerfs-project#461).
    fn locate_places(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<crate::location::ObjectLocation>,
    ) -> Result<(), PersistenceError> {
        let mut rows = Vec::new();
        self.locate(ids, &mut rows)?;
        out.extend(rows.into_iter().map(|row| row.location));
        Ok(())
    }
    /// Whether [`Self::visit_packs`] is there. Where it is not, small files are
    /// read as single objects are.
    fn reads_ranges(&self) -> bool {
        false
    }
    /// Offset reads of payload packs `ids`, in that order, for a scan window:
    /// `visit` gets each pack's position and its length and reader, or why that
    /// pack cannot be had (`Missing` when it is not there), and answers whether
    /// to go on. What it reads is unauthenticated until the objects rebuilt from
    /// it pass their id hash.
    fn visit_packs(
        &self,
        _ids: &[i64],
        _visit: &mut VisitPack<'_>,
    ) -> Result<(), PersistenceError> {
        Err(PersistenceError::BackendUnavailable)
    }
    /// Reads the stored inode values of at most READ_OBJECT_LIMIT distinct
    /// ascending ordinals in one statement execution of one transaction. Rows
    /// come back in ordinal order; an ordinal with no stored value is omitted.
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError>;
    /// Optional single flight for two ordinary inode-value requests. Each
    /// slice obeys the same bound and ordering as `inode_values`. False means
    /// the provider declined before issuing either request.
    fn inode_values_pair(
        &self,
        _ordinals: [&[u32]; 2],
        _out: &mut [Vec<InodeValueRow>; 2],
    ) -> Result<bool, PersistenceError> {
        Ok(false)
    }
    /// Reads at most 8,192 signature rows, in insertion order, once per handle.
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError>;
    /// Allocates one block of pack ids and/or pooled ordinals.
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError>;
    /// Largest pack a localized acquisition takes whole and keeps for later
    /// demands. A provider whose every ranged read is a network round trip
    /// raises it to the pack limit; the default takes only packs no larger
    /// than their control prefix. Bounded caches still bound what is kept.
    fn whole_pack_bytes(&self) -> usize {
        super::PACK_READ_PREFIX_BYTES
    }
    /// Whether the reader also fetches the chains it knows from its own
    /// cache in one `read_groups` wave (#758): the bases this handle
    /// published, followed through its authoritative locators. A provider
    /// whose every read is a network round trip returns true; the default
    /// reads each level when the walk reaches it.
    fn batched_chain_reads(&self) -> bool {
        false
    }

    /// The checked catalog generation for captured immutable locator sharing.
    fn captured_locator_generation(&self) -> Option<u64> {
        None
    }
    /// Canonical bytes one preparation wave holds and one publication carries,
    /// and the sealed bytes it publishes. The default is the shared
    /// transaction bound, 4 MiB less one byte; a provider whose every
    /// statement is a network round trip may take more, within
    /// [`crate::policy::PUBLICATION_BYTES_MAX`], so fewer publications carry
    /// the same Save. The Save holds up to this many bytes of pending objects
    /// and sealed packs before it publishes them.
    fn publication_bytes(&self) -> u64 {
        crate::policy::TRANSACTION_CANONICAL_BYTES_LIMIT
    }
    /// Prospective physical rows and submitted bytes for one immutable pack.
    /// Monolithic providers use one row and the original body-byte charge.
    /// Providers with unit fanout return its exact cost before publication.
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        Ok((1, pack.body().len() as u64))
    }
    /// Atomically registers at most TRANSACTION_ROW_LIMIT rows and the canonical
    /// byte budget, with first-wins object insertion. All sealed bodies, inode
    /// value rows, signature changes and ordinal changes belong to this unit.
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError>;
    /// Publishes a wave while accepting captured Commit output, before the
    /// history lane and before finish. Providers may select a bounded flight.
    fn publish_captured(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.publish(batch)
    }
    /// A handle on a connection of its own, for one Save, that publishes
    /// captured waves while this one keeps reading, so a captured Save
    /// publishes several waves while it prepares the next (#342). Waves on
    /// different peers may commit in any order. The Save owns what this
    /// returns: no other Save uses it, and dropping it closes the
    /// connection. A provider may cap how many are open at once for every
    /// Save on this handle together; past the cap, or with no peers at all,
    /// `None` at once (never a wait): publish on this handle.
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackPersistence>>, PersistenceError> {
        Ok(None)
    }
    /// [`Self::publish_captured`] for a wave sent on a publication peer while
    /// earlier waves are still in flight: `after` answers once the previous
    /// wave's publication ended, whether it committed. This wave commits
    /// only after one that committed and never after one that did not
    /// (refused `Cancelled`, nothing written), so waves commit in the order
    /// they were sent. A provider may upload before `after` answers.
    fn publish_captured_after(
        &self,
        batch: &Publication,
        after: Option<std::sync::mpsc::Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        previous_committed(after)?;
        self.publish_captured(batch)
    }
    /// Publishes the held tail of captured Commit before binding continuation,
    /// with the ordinary standalone publication's outcome and custody.
    fn publish_captured_tail(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.publish(batch)
    }
}
