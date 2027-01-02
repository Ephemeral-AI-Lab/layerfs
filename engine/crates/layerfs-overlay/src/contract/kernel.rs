//! Kernel connection identity and one atomic semantic observation's custody.
use crate::{Inode, KernelDirectory, OpenFile, OverlayResult, Publication};

/// One engine-minted kernel connection. Copying the token acquires no owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KernelMount {
    pub(crate) engine: u64,
    pub(crate) owner: u64,
    pub(crate) root: u64,
    pub(crate) cache_directories: bool,
}
impl KernelMount {
    pub const fn engine(self) -> u64 {
        self.engine
    }
    pub const fn owner_id(self) -> u64 {
        self.owner
    }
    pub const fn root_serial(self) -> u64 {
        self.root
    }
}

/// One step of a kernel-known directory's retained parent chain: the
/// directory, its parent and the name it had there when the step was recorded
/// (at LOOKUP, MKDIR, a READDIRPLUS handle or a move through the mount). An
/// install can change the view beneath a recorded step; a caller that needs
/// the current ancestry checks each step's name against the current view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelLink {
    pub serial: u64,
    pub parent: u64,
    pub name: Vec<u8>,
}

/// What the kernel may know of some files, and where it learned them
/// (`Overlay::kernel_lookups`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct KernelLookups {
    /// The referenced ones, in the order asked for.
    pub serials: Vec<u64>,
    /// Distinct parents in the window, empty when all parents are needed.
    pub folders: Vec<u64>,
    /// Last known parent at the time of a multi-folder lookup. Wait only
    /// through this key, even if new folders keep arriving.
    pub all_through: Option<u64>,
}

/// Folder barriers for one notification pass. A window can repeat a wait
/// after eviction. Once all pre-existing folders have been covered no
/// further wait is needed for answers decided before this pass.
#[derive(Default)]
pub struct KernelAnswers {
    recent: std::collections::BTreeSet<u64>,
    all: bool,
}
impl KernelAnswers {
    pub fn wait<E>(
        &mut self,
        known: KernelLookups,
        mut page: impl FnMut(u64, u64) -> Result<Vec<u64>, E>,
        mut answered: impl FnMut(u64) -> Result<(), E>,
    ) -> Result<Vec<u64>, E> {
        if !self.all {
            if let Some(end) = known.all_through {
                let mut after = 0;
                while after < end {
                    let parents = page(after, end)?;
                    let Some(&last) = parents.last() else { break };
                    for parent in parents {
                        if !self.recent.contains(&parent) {
                            answered(parent)?;
                        }
                    }
                    after = last;
                }
                self.all = true;
            } else {
                for parent in known.folders {
                    if self.recent.contains(&parent) {
                        continue;
                    }
                    answered(parent)?;
                    if self.recent.len() == PARENT_WINDOW {
                        self.recent.clear();
                    }
                    self.recent.insert(parent);
                }
            }
        }
        Ok(known.serials)
    }
}
pub(crate) const PARENT_WINDOW: usize = 512;

/// Result of the caller's bounded semantic decision over one SourceRows view.
/// None requires no acquisition (for example missing facts or a negative name).
pub enum KernelDecision<T> {
    Needs(T),
    Finished { inode: Option<Inode>, value: T },
}
/// The deciding value is retained independently of transaction completion.
/// On an uncertain completion it is evidence, never authority to send success.
#[derive(Debug)]
pub struct KernelObservation<T> {
    pub decision: Option<T>,
    pub result: OverlayResult<()>,
    /// Open candidate minted inside the transaction, including failed/unknown
    /// completion. Only result Ok proves acquisition; never release/adopt this
    /// candidate on a guess when the original result failed or is uncertain.
    /// A successful observation is required before this can be used as a handle.
    pub open_candidate: Option<OpenFile>,
    /// Original directory-open candidate; usable only after successful result.
    pub directory_candidate: Option<KernelDirectory>,
}

/// Whether the kernel connection's logical admission has been revoked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KernelMountState {
    Live,
    Revoked,
    Gone,
}

/// Kernel custody one successful kernel mutation's reply hands over. It is
/// acquired in the publishing transaction, before any reply attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KernelEffect {
    /// A reply without an entry: write, attributes, unlink, rmdir, rename.
    None,
    /// An entry reply: one lookup reference on `serial` bound under `parent`.
    Entry {
        serial: u64,
        parent: u64,
        directory: bool,
    },
    /// A created regular file replied with its entry and an open descriptor.
    Open {
        serial: u64,
        parent: u64,
        writable: bool,
    },
}
/// One published kernel mutation and the descriptor it opened, if any.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KernelApplied {
    pub publication: Publication,
    pub file: Option<OpenFile>,
}
