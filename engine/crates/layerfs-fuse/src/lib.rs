//! Kernel connection/request ownership over existing Workspace semantics.
#![forbid(unsafe_code)]

mod dispatch;

#[cfg(target_os = "linux")]
pub mod attributes;
#[cfg(target_os = "linux")]
pub mod fusermount;
#[cfg(target_os = "linux")]
pub mod mount;
#[cfg(target_os = "linux")]
pub mod passthrough;
#[cfg(target_os = "linux")]
pub mod request;
#[cfg(target_os = "linux")]
pub mod session;

pub use dispatch::{
    DispatchError, FailureView, InputFailure, MountRequests, MountWork, Received,
    RequestDisposition, RequestFuture, RequestOwner, MAX_INPUT_BYTES, RECEIVE_SLOTS,
};
