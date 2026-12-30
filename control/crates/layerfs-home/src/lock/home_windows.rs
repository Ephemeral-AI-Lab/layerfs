//! A Windows home lock is one exclusive open. An exact-path acquisition
//! by the same thread shares the original guard. Conflicting paths are
//! arbitrated by Windows without any unlock, reopen or retry.
use super::entity::{self, EntityLock};
use crate::reply::outcome::stopped;
use layerfs_protocol::sdk::SdkRefusal;
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::OsString,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
};

pub use super::entity::WAIT;

thread_local! {
    static HELD: RefCell<HashMap<OsString, Weak<EntityLock>>> = RefCell::new(HashMap::new());
}

/// Releases the exclusive file when the last nested guard drops.
#[derive(Debug)]
pub struct HomeLock {
    _held: Arc<EntityLock>,
}

/// Acquire the home lock once.
pub fn take(home: &Path) -> Result<HomeLock, SdkRefusal> {
    take_stoppable(home, None)
}

/// Check the stop flag before creating a directory or entering a held home.
pub fn take_stoppable(home: &Path, stop: Option<&AtomicBool>) -> Result<HomeLock, SdkRefusal> {
    if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
        return Err(stopped(None, false, None));
    }
    HELD.with(|held| {
        let mut held = held.borrow_mut();
        held.retain(|_, lock| lock.strong_count() != 0);
        if let Some(owned) = held.get(home.as_os_str()).and_then(Weak::upgrade) {
            return Ok(HomeLock { _held: owned });
        }
        let guard = Arc::new(entity::take_current_making(
            &home.join("layerfs.lock"),
            WAIT,
            "Windows home is locked",
        )?);
        held.insert(home.as_os_str().to_owned(), Arc::downgrade(&guard));
        Ok(HomeLock { _held: guard })
    })
}
