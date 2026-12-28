//! A host operation, typed (layerfs-project#108): the request both sides
//! build and run (`call`) and its values at the edge (`frame`: the
//! `sandbox.host` frame and the one args map).
#[cfg(unix)]
mod call;
#[cfg(unix)]
#[doc(hidden)]
pub mod dispatch;
#[cfg(unix)]
mod frame;
#[cfg(unix)]
mod held;
#[cfg(unix)]
#[doc(hidden)]
pub mod send;

#[cfg(unix)]
pub use call::{Call, Deploy, Host, Op, Started, StoreUrl, OPS};
#[cfg(unix)]
pub use frame::{decode, encode, Sent};

mod message;
pub use message::Message;
