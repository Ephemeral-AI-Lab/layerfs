//! A project's records: its home entry, op intent, discovery and the
//! records a restore installs.
pub mod discovery;
pub mod intent;
#[doc(hidden)]
pub mod project;
#[doc(hidden)]
pub mod restored;
pub mod settle;
