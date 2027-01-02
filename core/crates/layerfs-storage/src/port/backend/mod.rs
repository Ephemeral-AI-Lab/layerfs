//! Unified catalog and immutable external-pack contract behind `PackPersistence`.
//!
//! Callers keep one publication and read path ([`PackPersistence`]). A backend
//! chooses per pack whether bytes live inline inside the catalog transaction
//! ([`PackPlacement::Inline`]) or outside it in an immutable object store
//! ([`PackPlacement::External`]).
//!
//! Production inline providers (`StorageProvider`, `PostgresStorage`) continue
//! to implement [`PackPersistence`] directly; Hybrid PostgreSQL (Schema 9)
//! and Cloudflare (`layerfs-project#294`) consume [`CatalogBackend`].
//!
//! External packs are written once with conditional create before the catalog
//! transaction runs. An existing object at the derived key is accepted only
//! after a single length-bounded read back verifies exact byte equality. A
//! failed or uncertain upload never authorizes a catalog reference, never
//! replays, and never deletes external bytes on the writer's failure path.
//!
//! Readers resolve every pack location through the catalog; bucket listings
//! never establish reachability. Deletion stays off [`ExternalPackStore`] and
//! behind [`ExternalPackRetirement`], which defaults to [`DisabledRetirement`].

mod adapter;
mod catalog;
mod external;
mod protocol;

pub use adapter::CatalogBackend;
pub use catalog::{validate_publication, CatalogPackLocation, CatalogPublication, PackCatalog};
pub use external::{
    ConfirmedExternalPack, DisabledRetirement, ExternalPackKey, ExternalPackRetirement,
    ExternalPackStore, ExternalPackWrite, ExternalStoreId, PackPlacement, RetirementFence,
    MAX_EXTERNAL_PACK_KEY_BYTES,
};
pub use protocol::{
    encode_pack_record_index, head_publish_allowed, verify_pack_record_index,
    verify_split_pack_record, AttemptBinding, AttemptState, CatalogFence, DupCheckState,
    OperationLookup, WholePackReclamationEstimate, RECORD_INDEX_HEADER_BYTES,
};
