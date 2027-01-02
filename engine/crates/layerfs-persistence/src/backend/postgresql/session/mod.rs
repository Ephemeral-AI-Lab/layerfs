//! One PostgreSQL connection: settings, transactions, statements and rows.
pub(crate) mod ahead;
pub(crate) mod alone;
pub(crate) mod arriving;
pub(crate) mod attempt;
pub(crate) mod connection;
pub(crate) mod diagnostics;
pub(crate) mod driver;
pub(crate) mod first;
mod keepalive;
pub(crate) mod pipeline;
pub(crate) mod prepare;
pub(crate) mod profile;
pub(crate) mod publication;
pub(crate) mod reopen;
pub(crate) mod rows;
pub(crate) mod tls;
pub(crate) mod transaction;
