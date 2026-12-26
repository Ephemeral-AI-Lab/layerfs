//! How bindings known from elsewhere stand in the current view.
//!
//! A changed name is kept by its directory and nothing tells where an inode is
//! bound, so a caller that names inodes brings the bindings it knows: those of
//! the installed base, and the kernel's own of the directories it looked up.
//! One short job says which of them hold. It writes nothing, and it leaves the
//! rows kept for the next change of a file as they are.
use crate::{db::integer, KernelLink, Overlay, OverlayError, OverlayResult, WorkspaceState};
use std::collections::BTreeSet;

/// Bindings one job looks at, each with one indexed read when a changed row of
/// the name may exist: a window of one job, not a limit of the namespace.
pub const STANDINGS: usize = 256;

/// How one binding of an inode stands in the current view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Standing {
    /// No changed row of the name: it binds what the installed base binds.
    Inherited,
    /// A changed row binds the name to this inode.
    Bound,
    /// A changed row took the name from this inode, which has another name
    /// unless it was `removed`. The row binds the name to `now`, or to nothing.
    Lost { removed: bool, now: Option<u64> },
}
/// What one job of [`Overlay::standings`] found.
#[derive(Clone, Debug)]
pub struct Standings {
    /// The view it looked at.
    pub state: WorkspaceState,
    /// Of each asked binding, in order.
    pub bindings: Vec<Standing>,
    /// The kernel's bindings of the asked directories and of those above
    /// them, each after the one below it. None is [`Standing::Lost`].
    pub above: Vec<(KernelLink, Standing)>,
    /// The directories to ask about next: the job looked at [`STANDINGS`]
    /// bindings before it came to these.
    pub rest: Vec<u64>,
}
impl Overlay {
    /// How `bindings` stand, and where the kernel last saw `directories` and
    /// the directories above them. A climb ends at the root, and at a
    /// directory the kernel does not know or saw at a name it lost.
    pub fn standings(
        &self,
        bindings: &[KernelLink],
        directories: &[u64],
    ) -> OverlayResult<Standings> {
        let Some(mut left) = STANDINGS.checked_sub(bindings.len()) else {
            return Err(OverlayError::Invalid("binding window"));
        };
        let state = self.live()?;
        let mut found = Standings {
            state,
            bindings: (bindings.iter())
                .map(|binding| self.standing(&state, binding))
                .collect::<OverlayResult<_>>()?,
            above: Vec::new(),
            rest: Vec::new(),
        };
        let mount = self.open.borrow().mount;
        let Some((mount, _)) = mount.filter(|(_, revoked)| !revoked) else {
            return Ok(found);
        };
        let mut climbed = BTreeSet::new();
        for &directory in directories {
            let mut at = directory;
            while at != mount.root && climbed.insert(at) {
                if left == 0 {
                    found.rest.push(at);
                    break;
                }
                let Ok(link) = self.kernel_link(mount, at) else {
                    break;
                };
                left -= 1;
                let standing = self.standing(&state, &link)?;
                if matches!(standing, Standing::Lost { .. }) {
                    break;
                }
                at = link.parent;
                found.above.push((link, standing));
            }
        }
        Ok(found)
    }
    fn standing(&self, state: &WorkspaceState, binding: &KernelLink) -> OverlayResult<Standing> {
        let now = match self.directory_entry(binding.parent, &binding.name)? {
            None => return Ok(Standing::Inherited),
            Some(row) if row.serial == Some(binding.serial) => return Ok(Standing::Bound),
            Some(row) => row.serial,
        };
        let serial = integer(binding.serial)?;
        let removed = match self.orphan_inode(serial)? {
            Some(inode) => inode.nlink == 0,
            None => (self
                .layers(serial, state.active.0, state.installed)?
                .first())
            .is_some_and(|row| row.nlink == 0),
        };
        Ok(Standing::Lost { removed, now })
    }
}
