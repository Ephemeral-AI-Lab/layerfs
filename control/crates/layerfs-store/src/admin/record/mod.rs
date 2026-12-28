//! A Store's own records: the Store record, its identity and its op
//! intent.
#[cfg(unix)]
#[doc(hidden)]
pub mod identity;
pub mod intent;
#[cfg(unix)]
pub mod leftovers;
#[cfg(unix)]
pub mod settle;
#[doc(hidden)]
pub mod store;
