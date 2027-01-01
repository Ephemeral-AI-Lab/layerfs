//! Kernel connection ownership: attach evidence, serving facts and drain.
mod attach;
mod drain;
mod forced;
mod invalidate;
mod state;
mod writeout;

pub(crate) use invalidate::Deferred;
pub use invalidate::Invalidator;
pub use state::{
    AttachFailure, AttachPhase, Drained, Forced, KernelSession, PendingCleanup, SessionConfig,
    SessionFacts, SessionObserver, StillMounted,
};
pub(crate) use writeout::Writeouts;
