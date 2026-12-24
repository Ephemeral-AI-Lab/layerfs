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
pub(crate) mod link_counts;
pub(crate) mod read;
pub(crate) mod streams;
pub(crate) mod walk;
pub(crate) use batch::BaseFiles;
pub(crate) use earlier::Replaced;
pub use link_counts::DIRECTORY_COUNT_CAPACITY;
pub(crate) use link_counts::REMEMBERED_DIRECTORIES;
pub use read::{BaseContent, BaseRead, BaseStat, BaseView};
