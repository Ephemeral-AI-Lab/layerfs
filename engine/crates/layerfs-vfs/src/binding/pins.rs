//! Files a mount's kernel reads from a local copy of their committed content
//! (FUSE read passthrough, layerfs-project#413), whose content a merged
//! install must not change.
//!
//! While the kernel holds such a copy for a file, every new open of that
//! file is served from it: an install that changed its content would leave
//! new opens reading the old bytes. So each passthrough open pins its serial
//! and holds the pin until its RELEASE. A merged Commit fences the serials its merge changes under its
//! mutation hold: a changed serial already pinned refuses the Commit
//! (`LiveConflict`, nothing published) when the merge changes its content;
//! one whose metadata alone changes, or that the merge removes, is exempt
//! (an open reader keeps its copy, as an unlinked file keeps its bytes) and
//! stays pinnable. A pin asked for a fenced serial is refused, so that open
//! is served as before. The fence ends after the install, whose own owner
//! job checks the fenced pins once more. An open either pinned before the
//! fence (the Commit is refused, or the serial is exempt), was refused a pin
//! (no passthrough), or pinned after the install and is checked below.
//! Every merged install holds a fence: the held check fences or refuses.
//!
//! An open pins only once it decided to pass through, after it read the
//! base. A first registration then checks that no install completed since
//! it began reading ([`KernelPins::installs`]): an install after the pin
//! meets it, one before it is seen and the open is served as before. An
//! open answered from an existing backing needs no such check: that
//! backing's handles hold pins of the serial, so no fence covers it and no
//! install changed its content. So an open answered the ordinary way never
//! keeps a pin, and no pin waits on a Store read.
//!
//! A pin ends at the RELEASE of its open. A mapping made through that open
//! outlives it and keeps showing the copy it mapped: the pin does not cover
//! mappings.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

/// One Workspace's pinned serials and the fence of the merge being installed.
#[derive(Debug, Default)]
pub struct KernelPins {
    state: Mutex<PinState>,
}
#[derive(Debug, Default)]
struct PinState {
    /// Pins held, per serial.
    held: HashMap<u64, usize>,
    /// Per fence held, the sorted serials its merge changes, the exempt
    /// ones left out. Mutation holds nest, so fences are counted, never one
    /// slot that a second could overwrite or a first clear.
    fenced: Vec<(u64, Arc<[u64]>)>,
    /// The next fence's number.
    next: u64,
    /// Installs completed.
    installs: u64,
}
impl PinState {
    fn fenced(&self, serial: u64) -> bool {
        self.fenced
            .iter()
            .any(|(_, fenced)| fenced.binary_search(&serial).is_ok())
    }
}
/// One passthrough open's pin, released when dropped.
#[derive(Debug)]
pub struct Pin {
    pins: Arc<KernelPins>,
    serial: u64,
}
/// A merged install's fence, lifted when dropped.
#[derive(Debug)]
pub struct PinFence {
    pins: Arc<KernelPins>,
    id: u64,
}
impl KernelPins {
    fn state(&self) -> MutexGuard<'_, PinState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
    /// Pins `serial`, unless the merge being installed changes it.
    pub fn pin(self: &Arc<Self>, serial: u64) -> Option<Pin> {
        let mut state = self.state();
        if state.fenced(serial) {
            return None;
        }
        *state.held.entry(serial).or_default() += 1;
        Some(Pin {
            pins: self.clone(),
            serial,
        })
    }
    /// The pinned serials among `changed` (sorted), sorted.
    pub fn pinned(&self, changed: &[u64]) -> Vec<u64> {
        among(&self.state(), changed)
    }
    /// Fences `changed` (sorted) but `exempt` (sorted) for a merged install:
    /// no pin is given to those serials until the fence is dropped. Refused,
    /// with the pinned ones, when any of them is pinned already. Fences may
    /// overlap (mutation holds nest); each lifts only its own.
    pub fn fence(self: &Arc<Self>, changed: &[u64], exempt: &[u64]) -> Result<PinFence, Vec<u64>> {
        let fenced: Arc<[u64]> = changed
            .iter()
            .filter(|serial| exempt.binary_search(serial).is_err())
            .copied()
            .collect();
        let mut state = self.state();
        let pinned = among(&state, &fenced);
        if !pinned.is_empty() {
            return Err(pinned);
        }
        let id = state.next;
        state.next += 1;
        state.fenced.push((id, fenced));
        Ok(PinFence {
            pins: self.clone(),
            id,
        })
    }
    /// The pinned serials among those any fence holds, sorted; none without
    /// a fence.
    pub fn pinned_fenced(&self) -> Vec<u64> {
        let state = self.state();
        let mut pinned: Vec<u64> = state
            .held
            .keys()
            .filter(|serial| state.fenced(**serial))
            .copied()
            .collect();
        pinned.sort_unstable();
        pinned
    }
    /// Installs completed in the Workspace so far. An open reads it before
    /// it reads the base and again after it pinned: a different count means
    /// the base it read may be gone.
    pub fn installs(&self) -> u64 {
        self.state().installs
    }
    /// An install completed: the Workspace shows a new base.
    pub fn installed(&self) {
        self.state().installs += 1;
    }
}
/// The work follows the pins held, a few, never the merge.
fn among(state: &PinState, changed: &[u64]) -> Vec<u64> {
    let mut pinned: Vec<u64> = state
        .held
        .keys()
        .filter(|serial| changed.binary_search(serial).is_ok())
        .copied()
        .collect();
    pinned.sort_unstable();
    pinned
}
impl Drop for Pin {
    fn drop(&mut self) {
        let mut state = self.pins.state();
        if let Some(count) = state.held.get_mut(&self.serial) {
            *count -= 1;
            if *count == 0 {
                state.held.remove(&self.serial);
            }
        }
    }
}
impl Drop for PinFence {
    fn drop(&mut self) {
        self.pins.state().fenced.retain(|(id, _)| *id != self.id);
    }
}
