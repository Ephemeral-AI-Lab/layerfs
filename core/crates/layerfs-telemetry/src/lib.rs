//! Environment-independent parent/child timing trees for LayerFS.
//!
//! One operation owns one bounded timing tree. The operation injects child
//! scopes into the components it calls and can attach independently completed
//! timing reports. The caller receives its original `Result` together with a
//! completed [`timer::TimingReport`] and decides what to do with it.
//!
//! The crate is `std`-only, depends on no product crate, performs no file I/O
//! and reads no global configuration. See the crate README for the model, the
//! aggregate limits and a runnable example.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod timer;
