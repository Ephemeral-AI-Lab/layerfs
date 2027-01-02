//! Checked storage policy, format profile and derived capacities.
//!
//! One persisted policy row describes the profile this Store was created with.
//! Open validates the row before any work and refuses conflicting overrides; a
//! Store is never silently migrated, and objects are never re-interpreted against
//! another construction cutoff. Threshold selection, maximum stored-object
//! validity and live-memory budgets are separate: raising the cutoff or a depth
//! never raises the others. Chain-work budgets scale with the cutoff alone, so
//! the largest whole file fits a chain; a depth never raises them.

use layerfs_content::{ConstructionPolicy, ContentError};

use crate::error::{StorageError, StorageResult};

/// Persisted profile identifier of this slice.
pub const FORMAT_PROFILE: u8 = 1;

/// Declared bounds shared by placement, transactions and reads.
pub const GROUP_LIMIT: usize = 65_536;
/// Target framed size of one ordinary or chunk group.
///
/// The owner seals a group once the framed length the *next* record would produce
/// passes this target, so the target is compared against the group's own framing
/// identity (`pack::assemble::framed_group_length`) rather than against a sum of
/// per-record framed lengths, which would count the shared count and end offsets
/// once per record.
pub const GROUP_TARGET: usize = 48 * 1024;
/// Largest assembled pack BLOB for the ordinary and chunk lanes.
pub const PACK_LIMIT: usize = 256 * 1024;
/// Largest group count in one pack.
pub const GROUP_COUNT_LIMIT: usize = 256;
/// Largest record count in one group.
pub const RECORD_COUNT_LIMIT: usize = 8_191;
/// Largest canonical object accepted by the shared profile.
pub const CANONICAL_LIMIT: usize = 16 * 1024 * 1024;
/// Objects held by one pending batch.
pub const BATCH_OBJECT_LIMIT: usize = 512;
/// Canonical bytes held by one pending batch, and therefore by one wave.
///
/// **The wave is bounded by the transaction it runs in.** A preparation wave
/// holds the Store's arbitration for its whole duration, every seal inside it
/// joins the one transaction the wave opened, and that transaction is
/// acknowledged at the wave's end (a Save's last wave with its sealed tail) - so the transaction's own declared capacity is
/// the bound that describes a wave, and this is that capacity rather than a
/// second, smaller figure with no stated relation to it.
///
/// The figure it replaces was 512 KiB, eight times below the transaction: the
/// row that motivated this bound wrote 302,406,480 canonical bytes in ~596 waves
/// of ~507 KiB, while every wave opened a transaction declared to accept 4 MiB.
/// The wave count is what the row paid for - one `BEGIN IMMEDIATE`, one locator
/// query, one presence seed, one collision check and one `COMMIT` per wave - and
/// none of those costs is proportional to the bytes the wave carries.
pub const WAVE_CANONICAL_BYTES_LIMIT: u64 = TRANSACTION_CANONICAL_BYTES_LIMIT;
/// Submitted rows in one open transaction.
pub const TRANSACTION_ROW_LIMIT: u64 = 8_191;
/// Canonical bytes submitted in one open transaction.
pub const TRANSACTION_CANONICAL_BYTES_LIMIT: u64 = 4 * 1024 * 1024 - 1;
/// Largest publication a provider may select
/// ([`crate::port::PackPersistence::publication_bytes`]): 16 MiB less one byte.
pub const PUBLICATION_BYTES_MAX: u64 = 16 * 1024 * 1024 - 1;
/// Sealed physical bytes per ordinary atomic publication, charged separately.
pub const TRANSACTION_PHYSICAL_BYTES_LIMIT: u64 = TRANSACTION_CANONICAL_BYTES_LIMIT;
/// Canonical bytes one group may hold before its lane seals it.
///
/// The group's own bound, and deliberately **not** the wave's. A group is a
/// framing unit inside one pack: its canonical bytes are what the owner projects
/// before deciding to seal (`cas::selection`), so the bound has to describe a
/// frame rather than a transaction. The two were the same constant, which is why
/// widening the wave's budget would otherwise have widened a frame's.
pub const GROUP_CANONICAL_BYTES_LIMIT: u64 = 512 * 1024;
/// Objects one authenticated read wave may demand.
///
/// One wave is one grouped SQL lookup plus one shared decode workspace, so the
/// reference's lookup page (128) is the wrong figure to copy here: a tree walk
/// demands a page's children at once. This is the declared ceiling for that
/// demand, and the C1 provider inherits it.
pub const READ_OBJECT_LIMIT: usize = 4_096;
/// Locators a Save keeps of the rows its own acknowledged publications won
/// (#414), newest first. They answer the Save's later demands for its own
/// published objects with no locate and without flooding the shared
/// locator cache. 14,336 rows is the most a hash table of 32,768 buckets
/// holds without growing (a full table with removed rows is rehashed in
/// place while at most half full), about 200 bytes a bucket with the
/// queue: at most about 7 MiB a Save (`IndexProfile::window_peak_bytes`
/// reports it), freed when it ends.
pub const SAVE_PUBLISHED_LOCATORS: usize = 14_336;
/// Locators a Save keeps of the similarity ring's FULL files, the bases its
/// proposals name (#414): one per ring slot, so no proposal locates its
/// base. About 1.4 MiB of rows and 1.3 MiB of index a Save, freed when it
/// ends (`IndexProfile::ring_peak_bytes`).
pub const SAVE_RING_LOCATORS: usize = 8_192;
/// Packs a Save published that it keeps in memory for its own later reads
/// (#414): its WholeFile-lane and metadata packs, the bases of its ring
/// proposals and of its own later metadata, oldest dropped first past this
/// many bytes and read from the Store again. The bodies are the
/// publication's own, so nothing is copied; freed when the Save ends.
pub const SAVE_OWN_PACK_BYTES: usize = 16 * 1024 * 1024;
/// Bytes of the packs a Save dropped past [`SAVE_OWN_PACK_BYTES`] that it
/// keeps in its local spill (#414, `port::PackSpill`): the bodies are on the
/// disk of the process doing the Save, not in memory (its page cache is
/// 2 MiB), so a pack proposed again long after it left memory is read
/// there instead of from the Store. 2 GiB reaches about 26,000 packs of
/// 80 KB back, past the oldest ring base a 19 GB Commit read (16,384 packs).
/// It is a bound, not an error: past it the Save spills no more packs,
/// serves those it spilled, and reads a later dropped pack from the Store.
/// The spill goes when the Save ends.
pub const SAVE_SPILL_BYTES: usize = 2 * 1024 * 1024 * 1024;
/// Packs one Save's spill holds, a bound as [`SAVE_SPILL_BYTES`] is: it
/// keeps the Save's table of spilled packs (about 80 bytes each) at most
/// about 5 MiB however small the packs are.
pub const SAVE_SPILL_PACKS: usize = 65_536;
/// Bytes of every Save's spill in one process together, a bound as
/// [`SAVE_SPILL_BYTES`] is: concurrent Saves of one daemon share the folder
/// with its Workspaces' overlays and merge spills. Counted in file bytes:
/// each pack's bytes plus what its pages add (8 KiB and about 0.1%: about
/// 10% on an 80 KiB pack, under 1% on a 1 MiB one).
pub const SPILL_PROCESS_BYTES: usize = 4 * 1024 * 1024 * 1024;
/// Free bytes a spill's disk must keep: a Save decides to spill only when
/// the disk has what every spill in the process may still write
/// ([`SPILL_PROCESS_BYTES`] less what they hold) and this much more free.
/// Pack spills then write into it at most one pack (about 16 MiB) per
/// spilling Save, charged but not yet written when another decides; other
/// users of the folder (overlays, merge spills) are not counted.
pub const SPILL_FREE_FLOOR_BYTES: u64 = 1024 * 1024 * 1024;
/// Absent marks a Save keeps within one wave (#414): the wave's membership
/// answers, cleared at each wave's start ([`crate::Storage`] demands), so a
/// wave of more objects than one locate page keeps the marks of its first
/// pages. Past it the marks are dropped whole, as a reader's are past
/// [`READ_OBJECT_LIMIT`]. About 3 MiB at most.
pub const SAVE_ABSENT_MARKS: usize = 16 * READ_OBJECT_LIMIT;
/// Total returned canonical bytes in one read wave, counting repeated demands.
pub const READ_CANONICAL_BYTES_LIMIT: usize = 32 * 1024 * 1024;
/// Encoded bytes of chunk groups a read's locate reply may carry at most
/// ([`crate::port::LocatedGroups`]): what one group read returns.
pub const LOCATED_GROUP_BYTES: usize = DEPENDENCY_PACK_CACHE_BYTES;
/// The most objects a locate names whose reply carries groups: those of a
/// random read, or of a sequential read's steps up to about 1 MiB.
pub const LOCATED_GROUP_OBJECTS: usize = 32;
/// Encoded bytes of chunk groups that the reply to a locate of `objects` may
/// carry. A longer step of a sequential read brings none: its statement would
/// be open for longer than any before, and in a daemon's heap the buffers of
/// its reply would lie among the chunks, which stay for long.
pub const fn located_group_bytes(objects: usize) -> usize {
    match objects <= LOCATED_GROUP_OBJECTS {
        true => LOCATED_GROUP_BYTES,
        false => 0,
    }
}
/// Canonical bytes a whole-file object adds over its raw payload: the 13-byte
/// bytes-role envelope and the 10-byte whole-file value header. The chunk lane's
/// equivalent is 21 bytes, because a chunk value carries only its eight-byte
/// magic, and the frozen codec profile holds both limits.
pub const WHOLE_FILE_CANONICAL_OVERHEAD: usize = 23;

/// Framing bytes a singleton pack adds around its single record.
pub const SINGLETON_FRAMING_SLACK: usize = 4_096;
/// Largest assembled singleton pack: one maximum canonical record plus framing.
pub const SINGLETON_PACK_LIMIT: usize = CANONICAL_LIMIT + SINGLETON_FRAMING_SLACK;

/// Chain-work budgets, in multiples of the construction cutoff, so the largest
/// whole file always fits a chain alone. A depth never raises them: a deeper
/// chain is still bounded by the bytes it may decode and encode. At the default
/// 128 KiB cutoff they are 512 KiB canonical and 256 KiB encoded.
/// Cutoffs of canonical bytes one dependency chain may reconstruct.
pub const CHAIN_CANONICAL_CUTOFFS: u64 = 4;
/// Cutoffs of encoded bytes one dependency chain may read.
pub const CHAIN_ENCODED_CUTOFFS: u64 = 2;
/// Complete bodies or selected encoded groups one operation may retain.
///
/// Owner: the save operation that fills it. Bound: this many bytes of pack bodies.
/// Live multiplicity: one cache per existing reader/save/pooled owner; a pack
/// has either one whole body or distinct encoded units in that cache. Lifetime:
/// the operation. Release: dropped with the operation; capacity pressure releases
/// only the least-recently-used bodies/units needed for admission. Count is also
/// bounded by READ_OBJECT_LIMIT. Released bytes are acquired again when needed;
/// the bound costs work and never correctness.
pub const DEPENDENCY_PACK_CACHE_BYTES: usize = 2 * 1024 * 1024;
/// Most bytes one classified group read requests: a Save's page of base groups
/// and the page after it (#433), each at most
/// [`DEPENDENCY_PACK_CACHE_BYTES`].
pub const GROUP_READ_BYTES: usize = 2 * DEPENDENCY_PACK_CACHE_BYTES;
/// Unused pooled ordinals a keeping Storage handle keeps after a finished
/// Save, for its next Save (#768, `Storage::keeping_ordinals`).
///
/// Owner: one Storage handle its owner keeps between Saves (the Store
/// service's Commit producers). At every acknowledged finish the Save
/// releases its unused ordinal tail past `next + KEPT_ORDINALS`: the Store's
/// counter is rewound there when nothing was reserved after the block, and
/// the handle keeps `[next, next + KEPT_ORDINALS)`, so a small next Save
/// assigns its new values without a reservation; a larger one refills as
/// before. A handle that does not keep ordinals releases every unused one at
/// finish, as before #768. Release: the owner returns the kept ordinals
/// before it drops the handle in order (`Storage::release_kept_ordinals`,
/// the same conditional rewind, one attempt), so only a crash or an unknown
/// outcome loses them: at most this many per lost handle (plus, as before,
/// a tail whose rewind did not apply). Saves on separate handles leave gaps
/// of at most this many ordinals between their values.
pub const KEPT_ORDINALS: usize = 128;
/// Rebuilt pooled chain elements one Save keeps (#1409).
///
/// Owner: the Save's pooled reader. Bound: this many bytes of physical leaf
/// bodies and program pages, plus a small charge per element, in what it
/// holds; that is taken off [`SAVE_RESOLVED_CACHE_BYTES`] after each demand,
/// so both together pass it by what one demand adds at most. Lifetime: that
/// of the resolved objects. Release: the older half when the newer one fills,
/// and everything with the Save, or the Commit that carries it. It holds only
/// representations the Store has: a copy this Save has yet to publish may
/// lose to another writer's, whose depth and ordinals differ. A merge reads
/// several versions of one inode page (base, head, result), whose chains
/// share most elements; a released element is rebuilt again, so the bound
/// costs work and never correctness.
pub const SAVE_CHAIN_MEMO_BYTES: usize = 1024 * 1024;
/// Canonical bytes one Save keeps of the objects it resolved (#364).
///
/// Owner: one Save. Bound: this many canonical bytes plus a small charge per
/// value, less what the Save's chain memo holds ([`SAVE_CHAIN_MEMO_BYTES`]).
/// Live multiplicity: one per open Save. Lifetime: the Save, or the
/// Commit that carries it from Save to Save
/// ([`crate::Storage::carrying_pages`]). Release: least recently read first,
/// and everything with its owner. A released value is
/// resolved again from the Store, so the bound costs work and never correctness.
pub const SAVE_RESOLVED_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Canonical bytes one Save keeps of the whole-file objects it stored FULL
/// (#810).
///
/// Owner: one Save. Bound: this many canonical bytes plus a small charge per
/// value. Live multiplicity: one per open Save. Lifetime: the Save. Release:
/// least recently kept first, and everything with the Save. The similarity
/// ring proposes such an object as a delta base while it may still be
/// unpublished; a kept copy lets selection try it first and publish it early
/// only when the trial wins. A released copy publishes it as before, so the
/// bound costs round trips and never storage or correctness.
pub const SAVE_PENDING_BASE_BYTES: usize = 256 * 1024;
/// Canonical bytes one Save holds of whole-file objects waiting for their
/// delta base's publication (#810).
///
/// Owner: one Save. Bound: this many canonical bytes plus a small charge per
/// object. Live multiplicity: one per open Save. Lifetime: from the object's
/// selection to the end of its preparation wave, whose publication publishes
/// the bases. Release: at that wave's end, and everything with the Save. An
/// object that would cross the bound publishes its base first, as before, so
/// the bound costs round trips and never storage or correctness.
pub const SAVE_DEFERRED_BYTES: usize = 1024 * 1024;
/// Objects of one wave of a project import's Save (`Save::for_import`,
/// layerfs-project#544) where a read is a round trip
/// ([`crate::port::PackPersistence::batched_chain_reads`]), in place of
/// [`BATCH_OBJECT_LIMIT`]: every wave costs a locate and a publication, and a
/// tree of very small files fills many. So many new files, each with a ring
/// row, fit one publication of [`TRANSACTION_ROW_LIMIT`] rows. A wave that also
/// carries many files the wave before held back for their bases takes a second
/// one. This and the four below cost memory and, for very small files, CPU: a
/// local database would gain nothing and keeps a Commit's.
pub const IMPORT_BATCH_OBJECTS: usize = 3_500;
/// Canonical bytes of such a wave, where a publication could carry more.
/// PostgreSQL takes a publication in one message up to half as many pack
/// bytes, which a wave twice as long mostly passes. Files that do not shrink to
/// half would pass it too and only need more waves, so after a wave of those the
/// next one has the publication's whole size (`PendingBatch::follow`).
pub const IMPORT_BATCH_BYTES: u64 = 8 * 1024 * 1024;
/// Such a Save, in place of [`SAVE_PENDING_BASE_BYTES`]: with it and
/// [`IMPORT_DEFERRED_BYTES`] a base is seldom published early for one similar
/// file.
pub const IMPORT_PENDING_BASE_BYTES: usize = 8 * 1024 * 1024;
/// Such a Save, in place of [`SAVE_DEFERRED_BYTES`].
pub const IMPORT_DEFERRED_BYTES: usize = 8 * 1024 * 1024;
/// Such a Save, in place of [`SAVE_OWN_PACK_BYTES`]: it has no spill, so it
/// reads a pack it dropped, the base of a later similar file, back from the
/// Store.
pub const IMPORT_OWN_PACK_BYTES: usize = 64 * 1024 * 1024;
/// Decoded values one pooled reader may retain across one wave.
///
/// Owner: one pooled reader. Bound: this many canonical decoded value bytes. Live
/// multiplicity: one cache per reader, one copy per distinct value group. Lifetime:
/// the wave. Release: the whole cache is dropped when the next group would cross
/// the bound, or with the reader. Dropping it costs reads and the index window
/// still finds the group, so the bound costs work and never correctness.
pub const POOLED_VALUE_CACHE_BYTES: usize = 512 * 1024;
/// Decoded ordinary-lane group bodies one read wave may retain.
///
/// Owner: the read wave that decodes through it - one cache per wave, created by
/// the caller that owns the wave's pack cache and carried by every resolver in that
/// wave. Bound: this many decoded body bytes. Live multiplicity: one copy per
/// distinct `(pack, group)`. Lifetime: the wave; dropped with it. Release: the
/// whole decoded cache is released when the next body crosses its bound. This
/// policy is unchanged; selective eviction applies to encoded bodies/units. A
/// released body is decompressed again if a later record needs it, so the bound
/// costs work and never correctness.
///
/// A group body is immutable once published - a later append reaches a pack's
/// *new* groups and never rewrites an existing group's bytes - so a retained body
/// cannot go stale within a wave. Visibility is checked before the cache is
/// consulted, never after (see `encoding::delta::read::Resolver::decode_at`).
pub const DECODED_GROUP_CACHE_BYTES: usize = 512 * 1024;
/// Bytes a finished Save leaves of the packs it read, and as many of the
/// groups it decoded, to the next Save of its handle.
///
/// Owner: the Storage handle. Bound: this many bytes of each, the least
/// recently used released first. Live multiplicity: one per handle whose
/// owner does not drop them ([`crate::Storage::forget_reads`]): of the Store
/// service only its one idle handle keeps them, between file calls.
/// Lifetime: until the next Save, or the reader that continues this one,
/// takes them; a Save that does not finish drops its own. Small Commits write
/// against the same few packs again and again. A released body is read again,
/// so the bound costs work and never correctness.
pub const KEPT_READ_BYTES: usize = 256 * 1024;
/// Default pooled-metadata dependency depth.
pub const DEFAULT_METADATA_DELTA_MAX_DEPTH: u8 = 8;
/// Canonical bytes one pooled-metadata chain may reconstruct.
pub const METADATA_CHAIN_CANONICAL_LIMIT: u64 = 8 * 8_192;
/// Encoded bytes one pooled-metadata chain may read.
pub const METADATA_CHAIN_ENCODED_LIMIT: u64 = 17 * 8_193;
/// Largest physical pooled leaf record.
pub const METADATA_RECORD_LIMIT: usize = 8_192;
/// Match-comparison budget of one pooled delta trial, in bytes.
pub const METADATA_MATCH_BUDGET_BYTES: usize = 128 * 1024;
/// Largest canonical inode leaf object.
pub const INODE_LEAF_LIMIT: usize = 8_192;
/// Retained entries of the bounded metadata value index.
///
/// The index's live-byte bound is this entry count times the per-entry charge that
/// `PoolIndex::live_bytes` reports through `Store::pool_index_bytes`; there is no
/// separate byte ceiling. A 32 MiB constant with no reader used to sit beside it
/// and overstated the real bound by an order of magnitude.
pub const METADATA_INDEX_VALUES: usize = 131_072;
/// Persisted storage policy: one profile plus the configurable construction values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoragePolicy {
    format_profile: u8,
    small_file_threshold_bytes: u64,
    whole_file_delta_max_depth: u8,
    chunk_delta_max_depth: u8,
    metadata_delta_max_depth: u8,
    chunk_similarity_mode: crate::encoding::delta::chunk_index::ChunkSimilarityMode,
}

impl StoragePolicy {
    /// The default policy this slice creates and opens.
    pub const fn frozen_default() -> Self {
        let construction = ConstructionPolicy::frozen_default();
        Self {
            format_profile: FORMAT_PROFILE,
            small_file_threshold_bytes: construction.small_file_threshold_bytes(),
            whole_file_delta_max_depth: construction.whole_file_delta_max_depth(),
            chunk_delta_max_depth: construction.chunk_delta_max_depth(),
            metadata_delta_max_depth: DEFAULT_METADATA_DELTA_MAX_DEPTH,
            chunk_similarity_mode: crate::encoding::delta::chunk_index::ChunkSimilarityMode::Off,
        }
    }

    /// Builds a candidate; call [`Self::validated`] before persisting it.
    pub const fn new(
        format_profile: u8,
        small_file_threshold_bytes: u64,
        whole_file_delta_max_depth: u8,
        chunk_delta_max_depth: u8,
    ) -> Self {
        Self {
            format_profile,
            small_file_threshold_bytes,
            whole_file_delta_max_depth,
            chunk_delta_max_depth,
            metadata_delta_max_depth: DEFAULT_METADATA_DELTA_MAX_DEPTH,
            chunk_similarity_mode: crate::encoding::delta::chunk_index::ChunkSimilarityMode::Off,
        }
    }

    /// Builds a candidate with an explicit pooled-metadata depth.
    pub const fn with_metadata_depth(mut self, metadata_delta_max_depth: u8) -> Self {
        self.metadata_delta_max_depth = metadata_delta_max_depth;
        self
    }

    /// Builds a candidate with an explicit in-memory chunk similarity mode (#310).
    pub const fn with_chunk_similarity_mode(
        mut self,
        mode: crate::encoding::delta::chunk_index::ChunkSimilarityMode,
    ) -> Self {
        self.chunk_similarity_mode = mode;
        self
    }

    /// Configured in-memory chunk similarity mode (not persisted).
    pub const fn chunk_similarity_mode(
        self,
    ) -> crate::encoding::delta::chunk_index::ChunkSimilarityMode {
        self.chunk_similarity_mode
    }

    /// Rejects any profile or value this slice does not implement.
    pub fn validated(self) -> StorageResult<Self> {
        if self.format_profile != FORMAT_PROFILE {
            return Err(StorageError::UnsupportedPolicy {
                field: "format_profile",
            });
        }
        ConstructionPolicy::new(
            self.small_file_threshold_bytes,
            self.whole_file_delta_max_depth,
            self.chunk_delta_max_depth,
        )
        .validated()
        .map_err(|error| match error {
            ContentError::UnsupportedPolicy { field } => StorageError::UnsupportedPolicy { field },
            other => StorageError::Content(other),
        })?;
        if self.metadata_delta_max_depth > layerfs_content::MAXIMUM_DELTA_MAX_DEPTH {
            return Err(StorageError::UnsupportedPolicy {
                field: "metadata_delta_max_depth",
            });
        }
        Ok(self)
    }

    /// Persisted profile identifier.
    pub const fn format_profile(self) -> u8 {
        self.format_profile
    }

    /// Persisted construction cutoff.
    pub const fn small_file_threshold_bytes(self) -> u64 {
        self.small_file_threshold_bytes
    }

    /// Persisted whole-file dependency bound.
    pub const fn whole_file_delta_max_depth(self) -> u8 {
        self.whole_file_delta_max_depth
    }

    /// Persisted chunk dependency bound.
    pub const fn chunk_delta_max_depth(self) -> u8 {
        self.chunk_delta_max_depth
    }

    /// Persisted pooled-metadata dependency bound.
    pub const fn metadata_delta_max_depth(self) -> u8 {
        self.metadata_delta_max_depth
    }

    /// Construction policy C1 must use with this Store.
    pub const fn construction(self) -> ConstructionPolicy {
        ConstructionPolicy::new(
            self.small_file_threshold_bytes,
            self.whole_file_delta_max_depth,
            self.chunk_delta_max_depth,
        )
    }
}

impl Default for StoragePolicy {
    fn default() -> Self {
        Self::frozen_default()
    }
}

/// Capacities derived from the policy by checked arithmetic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageCapacities {
    /// Construction cutoff the profile selects representations with.
    pub small_file_threshold_bytes: u64,
    /// Largest canonical whole-file object under this cutoff.
    pub whole_file_canonical_limit: usize,
    /// Largest accepted whole-file codec frame under this cutoff.
    pub whole_file_frame_limit: usize,
    /// Whole-file codec window log.
    pub whole_file_window_log: i32,
    /// Largest assembled ordinary, chunk, compact or pooled pack.
    pub pack_limit: usize,
    /// Largest assembled singleton pack.
    pub singleton_pack_limit: usize,
    /// Largest group payload.
    pub group_limit: usize,
    /// Whole-file dependency bound.
    pub whole_file_delta_max_depth: u8,
    /// Chunk dependency bound.
    pub chunk_delta_max_depth: u8,
    /// Pooled-metadata dependency bound.
    pub metadata_delta_max_depth: u8,
    /// Canonical bytes one pooled-metadata chain may reconstruct.
    pub metadata_chain_canonical_limit: u64,
    /// Encoded bytes one pooled-metadata chain may read.
    pub metadata_chain_encoded_limit: u64,
    /// Canonical bytes one dependency chain may reconstruct.
    pub chain_canonical_limit: u64,
    /// Encoded bytes one dependency chain may read.
    pub chain_encoded_limit: u64,
    /// Objects held by one pending batch.
    pub batch_objects: usize,
    /// Canonical bytes held by one pending batch.
    pub batch_bytes: u64,
    /// Submitted rows per open transaction.
    pub transaction_rows: u64,
    /// Canonical bytes per open transaction.
    pub transaction_bytes: u64,
    /// Sealed physical bytes per open publication; no second body copy is owned.
    pub transaction_physical_bytes: u64,
    /// Objects one authenticated read wave may demand.
    ///
    /// A read wave is one grouped query with one decode workspace, so its size is
    /// a declared resource rather than an unbounded caller choice. The same
    /// figure bounds a save's own in-transaction read.
    pub read_objects: usize,
}

impl StorageCapacities {
    /// Derives the capacities of an accepted policy.
    pub fn from_policy(policy: StoragePolicy) -> StorageResult<Self> {
        let policy = policy.validated()?;
        let construction = policy.construction().capacities();
        let chain = |cutoffs: u64| {
            policy
                .small_file_threshold_bytes()
                .checked_mul(cutoffs)
                .ok_or(StorageError::UnsupportedPolicy {
                    field: "small_file_threshold_bytes",
                })
        };
        Ok(Self {
            small_file_threshold_bytes: policy.small_file_threshold_bytes(),
            whole_file_canonical_limit: construction.whole_file_canonical_limit,
            whole_file_frame_limit: construction.whole_file_frame_limit,
            whole_file_window_log: policy.construction().whole_file_window_log(),
            pack_limit: PACK_LIMIT,
            singleton_pack_limit: SINGLETON_PACK_LIMIT,
            group_limit: GROUP_LIMIT,
            whole_file_delta_max_depth: policy.whole_file_delta_max_depth(),
            chunk_delta_max_depth: policy.chunk_delta_max_depth(),
            metadata_delta_max_depth: policy.metadata_delta_max_depth(),
            metadata_chain_canonical_limit: METADATA_CHAIN_CANONICAL_LIMIT,
            metadata_chain_encoded_limit: METADATA_CHAIN_ENCODED_LIMIT,
            chain_canonical_limit: chain(CHAIN_CANONICAL_CUTOFFS)?,
            chain_encoded_limit: chain(CHAIN_ENCODED_CUTOFFS)?,
            batch_objects: BATCH_OBJECT_LIMIT,
            batch_bytes: WAVE_CANONICAL_BYTES_LIMIT,
            transaction_rows: TRANSACTION_ROW_LIMIT,
            transaction_bytes: TRANSACTION_CANONICAL_BYTES_LIMIT,
            transaction_physical_bytes: TRANSACTION_PHYSICAL_BYTES_LIMIT,
            read_objects: READ_OBJECT_LIMIT,
        })
    }

    /// The same capacities with a provider's publication size
    /// ([`crate::port::PackPersistence::publication_bytes`]) as the wave and
    /// transaction byte bounds. A size below the shared bound or above
    /// [`PUBLICATION_BYTES_MAX`] is refused.
    pub fn with_publication_bytes(self, bytes: u64) -> StorageResult<Self> {
        if !(TRANSACTION_CANONICAL_BYTES_LIMIT..=PUBLICATION_BYTES_MAX).contains(&bytes) {
            return Err(StorageError::UnsupportedPolicy {
                field: "publication_bytes",
            });
        }
        Ok(Self {
            batch_bytes: bytes,
            transaction_bytes: bytes,
            transaction_physical_bytes: bytes,
            ..self
        })
    }

    /// Dependency bound for one role's prospective delta selection.
    ///
    /// Every payload role uses its own configured bound, and a pooled metadata
    /// leaf uses the pooled bound it is persisted with: mapping a role to another
    /// role's depth would silently select against the wrong policy.
    pub const fn delta_depth_for_role(self, role: layerfs_content::ObjectRole) -> u8 {
        match role {
            layerfs_content::ObjectRole::Chunk => self.chunk_delta_max_depth,
            layerfs_content::ObjectRole::InodeLeaf => self.metadata_delta_max_depth,
            _ => self.whole_file_delta_max_depth,
        }
    }
}
