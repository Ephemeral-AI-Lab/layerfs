//! How a Sandbox call reaches where it runs: the daemon channel
//! (`daemon`), Workspace calls straight to a forwarded daemon (`direct`),
//! the inspect route (`inspect`), a host operation here or in the
//! machine's worker (`machine`) and a mount's daemon (`place`).
pub mod daemon;
#[doc(hidden)]
pub mod direct;
pub mod inspect;
#[doc(hidden)]
pub mod machine;
pub mod place;
