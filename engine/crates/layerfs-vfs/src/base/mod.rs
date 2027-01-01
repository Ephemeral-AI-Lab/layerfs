//! Responsibility-scoped implementation modules and reexports.
pub(crate) mod ahead;
pub(crate) mod batch;
pub(crate) mod cache;
pub(crate) mod earlier;
pub(crate) mod fetch;
pub(crate) mod fetchers;
pub(crate) mod file_facts;
pub(crate) mod inode_memo;
pub(crate) mod lengths;
pub(crate) mod read;
pub(crate) mod runs;
pub(crate) mod streams;
pub(crate) mod streams_batch;
pub(crate) mod walk;
pub(crate) use batch::BaseFiles;
pub(crate) use earlier::Replaced;
pub use read::{BaseContent, BaseRead, BaseStat, BaseView};
