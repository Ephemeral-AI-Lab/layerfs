//! A Store's own records: the Store record, its identity and its op
//! intent.
#[doc(hidden)]
pub mod identity;
pub mod intent;
pub(crate) mod leftovers;
pub mod settle;
#[doc(hidden)]
pub mod store;
