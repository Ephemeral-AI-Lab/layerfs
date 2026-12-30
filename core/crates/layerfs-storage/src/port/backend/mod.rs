//! Unified catalog and immutable external-pack contract behind `PackPersistence`.
//!
//! Callers keep one publication and read path ([`PackPersistence`]). A backend
//! chooses per pack whether bytes live inline inside the catalog transaction
//! ([`PackPlacement::Inline`]) or outside it in an immutable object store
//! ([`PackPlacement::External`]).
//!
//! Production inline providers (`StorageProvider`, `PostgresStorage`) continue
//! to implement [`PackPersistence`] directly; Hybrid PostgreSQL (`layerfs#1693`)
//! and Cloudflare (`layerfs-project#294`) are planned consumers of
//! [`CatalogBackend`].
//!
//! External packs are written once with conditional create before the catalog
//! transaction runs. An existing object at the derived key is accepted only
//! after a length-bounded read back verifies exact byte equality. A failed or
//! uncertain upload never authorizes a catalog reference, never replays, and
//! never deletes external bytes on the writer's failure path.
//!
//! Readers resolve every pack location through the catalog; bucket listings
//! never establish reachability. Deletion stays off [`ExternalPackStore`] until
//! garbage collection rules out live references, pending publications, active
//! readers and retiring-key reuse.

mod adapter;
mod catalog;
mod external;

pub use adapter::CatalogBackend;
pub use catalog::{validate_publication, CatalogPackLocation, CatalogPublication, PackCatalog};
pub use external::{
    ConfirmedExternalPack, ExternalPackKey, ExternalPackStore, ExternalPackWrite, ExternalStoreId,
    PackPlacement, MAX_EXTERNAL_PACK_KEY_BYTES,
};
