//! Where a Store lives: a sqlite file on a machine (`sqlite`) or a
//! PostgreSQL database (`postgresql`). The two never import each other.
pub mod postgresql;
#[cfg(unix)]
pub mod sqlite;
#[cfg(windows)]
#[path = "sqlite/windows.rs"]
pub mod sqlite;
