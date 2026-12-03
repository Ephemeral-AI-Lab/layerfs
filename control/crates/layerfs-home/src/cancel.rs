//! The process-wide cancel request (#804 §6): the `layerfs` command's signal
//! thread sets it on the first SIGINT or SIGTERM during `store upgrade`, and
//! the upgrade reads it until its `commit` phase starts. The call clears
//! it once its answer is decided ([`clear`]), so a long-lived process (an
//! SDK host) is not left cancelling every later call.
use std::cell::RefCell;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

thread_local! {
    static SCOPED: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Runs one call with a cancellation flag local to that call's thread.
/// Restores the previous scope even when the call unwinds.
pub fn with_flag<T>(flag: Arc<AtomicBool>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<AtomicBool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SCOPED.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(SCOPED.with(|slot| slot.replace(Some(flag))));
    run()
}

/// Uses the current SDK or worker call's flag, or the CLI signal flag.
pub fn with_current<T>(run: impl FnOnce(&AtomicBool) -> T) -> T {
    let scoped = SCOPED.with(|slot| slot.borrow().clone());
    run(scoped.as_deref().unwrap_or(&REQUESTED))
}

static REQUESTED: AtomicBool = AtomicBool::new(false);

/// The flag itself, for a call that hands it to the engine.
pub fn flag() -> &'static AtomicBool {
    &REQUESTED
}

/// Asks the running call to stop.
pub fn request() {
    REQUESTED.store(true, Ordering::SeqCst);
}

/// Whether a cancel was asked for.
pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// Drops a cancel request: the call it was for has answered.
pub fn clear() {
    REQUESTED.store(false, Ordering::SeqCst);
}
