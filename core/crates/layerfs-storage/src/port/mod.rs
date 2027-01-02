//! Bounded physical persistence contract.
mod backend;
pub(crate) mod object_key;
pub(crate) mod pack_read;
mod persistence;
mod spill;
pub use backend::{
    encode_pack_record_index, head_publish_allowed, validate_publication, verify_pack_record_index,
    verify_split_pack_record, AttemptBinding, AttemptState, CatalogBackend, CatalogFence,
    CatalogPackLocation, CatalogPublication, ConfirmedExternalPack, DisabledRetirement,
    DupCheckState, ExternalPackKey, ExternalPackRetirement, ExternalPackStore, ExternalPackWrite,
    ExternalStoreId, OperationLookup, PackCatalog, PackPlacement, RetirementFence,
    WholePackReclamationEstimate, MAX_EXTERNAL_PACK_KEY_BYTES, RECORD_INDEX_HEADER_BYTES,
};
pub use object_key::ObjectKey;
pub use pack_read::persisted::PersistedPack;
pub use persistence::{
    previous_committed, BasePlace, GroupRead, GroupReadAnswer, GroupTaker, LocatedGroups,
    PackPersistence, PersistenceError, Publication, Published, PublishedPack, Reserve, Reserved,
};
pub use spill::{PackSpill, PackSpills};

pub use pack_read::selection::{
    PackRange, PackRangeBodies, PackReadChoice, PackReadPlan, PersistedPackRanges,
    PersistedPackRead, PACK_READ_PREFIX_BYTES, PACK_SCAN_BYTES,
};

pub use pack_read::scoped::{AcquiredPackRead, AcquiredPackUnits};
pub(crate) use pack_read::selection::check_ranges;
