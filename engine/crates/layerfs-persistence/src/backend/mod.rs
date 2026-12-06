//! The Store engine seam (#506): SQLite and PostgreSQL, both always
//! built. Shared Metadata, Objects and history semantics reach
//! an engine only through [`Mechanics`] and [`HistoryStatements`].
pub(crate) mod admission;
pub(crate) mod error;
#[cfg(feature = "store-fault")]
pub mod fault;
pub(crate) mod postgresql;
pub(crate) mod seam;
pub(crate) mod sqlite;
pub(crate) use seam::ORDINAL_END;
pub(crate) use seam::{Column, Engine, HistoryStatements, Mechanics, Ranked};
pub(crate) use sqlite::metadata::locations as metadata_locations;
pub(crate) use sqlite::objects::publish;
pub(crate) use sqlite::session::connection::Session;
pub(crate) use sqlite::session::transaction::Transaction;
