//! How a Sandbox call reaches where it runs: the daemon channel
//! (`daemon`), the inspect route (`inspect`), a host operation here or in the
//! machine's worker (`machine`) and a mount's daemon (`place`).
pub mod daemon;
#[cfg(unix)]
pub mod inspect;
#[doc(hidden)]
pub mod machine;
#[cfg(unix)]
pub mod place;
