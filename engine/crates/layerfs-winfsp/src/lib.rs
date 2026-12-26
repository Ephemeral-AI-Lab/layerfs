//! Experimental Windows kernel route over the shared mount ports.
#![cfg(windows)]
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
mod abi;
mod kernel;
#[allow(unsafe_code)]
mod native;
use abi::{Node, Status, INVALID, IO, UNSUPPORTED};
pub use native::Drive;
