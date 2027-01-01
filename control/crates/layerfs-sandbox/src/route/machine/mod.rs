//! A host operation, typed (layerfs-project#108): the request both sides
//! build and run (`call`) and its values at the edge (`frame`: the
//! `sandbox.host` frame and the one args map).
mod call;
#[doc(hidden)]
pub mod dispatch;
mod frame;
mod held;
#[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
#[doc(hidden)]
pub mod host_worker;
#[doc(hidden)]
pub mod send;

pub use call::{Call, Deploy, Host, Message, Op, Started, StoreUrl, OPS};
pub use frame::{decode, encode, Sent};
