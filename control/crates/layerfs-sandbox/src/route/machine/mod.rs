//! A host operation, typed (layerfs-project#108): the request both sides
//! build and run (`call`) and its values at the edge (`frame`: the
//! `sandbox.host` frame and the one args map).
mod call;
#[doc(hidden)]
pub mod dispatch;
mod frame;
mod held;
#[doc(hidden)]
pub mod send;
mod stream;

pub use call::{Call, Deploy, Host, Message, Op, Started, StoreUrl, OPS};
pub use frame::{decode, encode, Sent};
