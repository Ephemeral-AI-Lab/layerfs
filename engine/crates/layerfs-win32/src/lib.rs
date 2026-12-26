//! Windows-only queries on private overlay and spill storage. No WinFsp dependency.
#![cfg(windows)]
#![deny(unsafe_code)]
#![deny(missing_docs)]

#[allow(unsafe_code)]
pub mod child;
pub mod links;
#[allow(unsafe_code)]
pub mod ntfs;
#[allow(unsafe_code)]
pub mod private;
#[allow(unsafe_code)]
pub mod writer;
