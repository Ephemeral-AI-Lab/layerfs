//! The Store calls that manage a Store rather than read or change its
//! data: the ones that check its users (`with_users`) and the host
//! worker's Store side (`host_worker`).
#[cfg(feature = "store-fault")]
#[doc(hidden)]
pub mod fault;
pub(crate) mod formats;
#[cfg(unix)]
pub mod host_worker;
pub mod input;
#[cfg(unix)]
pub mod maintenance;
#[cfg(unix)]
pub mod open;
pub mod record;
#[cfg(unix)]
pub mod route;
pub mod stage;
#[cfg(unix)]
pub mod status;
#[cfg(unix)]
pub mod verify;
#[cfg(unix)]
pub mod with_users;
