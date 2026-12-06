//! Reclamation off the caller's path: the one thread of a Workspace roster,
//! the bounded step it runs, and the share a mutation takes when the thread
//! has fallen behind.
pub mod drainer;
#[cfg(feature = "daemon-fault")]
pub mod fault;
pub mod step;
