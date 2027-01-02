//! Exact kernel directory owners and retained current parent relationships.
use crate::{
    db::integer, open::KernelParent, KernelDirectory, KernelLink, KernelMount, Overlay,
    OverlayError, OverlayResult,
};
impl Overlay {
    /// Called by the deciding lookup/mutation transaction for a directory only,
    /// with the name that binds it in `parent` in that transaction's view.
    /// Its FK follows existing independent file custody, including open dirs.
    pub(crate) fn set_kernel_parent(
        &self,
        mount: KernelMount,
        serial: u64,
        (parent, known): (u64, bool),
        name: &[u8],
    ) -> OverlayResult<()> {
        integer(serial)?;
        integer(parent)?;
        self.open.borrow_mut().parents.put(
            serial,
            KernelParent {
                known,
                owner: mount.owner,
                parent,
                name: name.into(),
            },
        );
        Ok(())
    }
    pub(crate) fn kernel_parent(&self, mount: KernelMount, serial: u64) -> OverlayResult<u64> {
        self.kernel_link(mount, serial).map(|link| link.parent)
    }
    pub(crate) fn kernel_link(&self, mount: KernelMount, serial: u64) -> OverlayResult<KernelLink> {
        self.available()?;
        self.open
            .borrow()
            .parents
            .rows
            .get(&serial)
            .filter(|row| row.owner == mount.owner)
            .map(|row| KernelLink {
                serial,
                parent: row.parent,
                name: row.name.to_vec(),
            })
            .ok_or(OverlayError::Stale)
    }
    pub(crate) fn retain_kernel_directory(
        &self,
        mount: KernelMount,
        request: &[u8; 8],
        serial: u64,
    ) -> OverlayResult<KernelDirectory> {
        self.kernel_parent(mount, serial)?;
        let owner = self.mint_owner()?;
        // Only the first reader can fill or consume the inode cache. A
        // second descriptor must not hold positions from that cache across
        // a rewind, or repeated edits could pin every past listing.
        let cookies = {
            let state = self.open.borrow();
            if mount.cache_directories && state.references(integer(serial)?).opens == 0 {
                state
                    .kernel_reference(mount.owner, serial)
                    .ok_or(OverlayError::Stale)?
                    .owner
            } else {
                owner
            }
        };
        let directory = KernelDirectory {
            mount,
            owner,
            serial,
            cookies,
        };
        let request = u64::from_be_bytes(*request);
        {
            let mut state = self.open.borrow_mut();
            let held = crate::open::DirectoryState {
                directory,
                floor: 0,
                end: None,
            };
            let request = (mount.owner, request);
            state
                .directories
                .insert(owner, request, held, "duplicate directory request")?;
            if !directory.caches_listing() || !state.cookies.contains_key(&cookies) {
                state.open_cookies(cookies)?;
            }
        }
        self.file_ref(integer(serial)?, true)?;
        Ok(directory)
    }
    /// The caller already fenced this exact open descriptor.
    pub(super) fn held_directory(&self, handle: u64) -> OverlayResult<crate::open::DirectoryState> {
        self.open
            .borrow()
            .directories
            .get(handle)
            .map(|(held, _)| held)
            .ok_or(OverlayError::Stale)
    }
    /// RELEASEDIR in one visit: the fence reads the Workspace and checks the
    /// exact descriptor in memory. The handle and its references are released,
    /// and any private replies detached. A closed Workspace still releases
    /// its descriptors.
    pub fn close_kernel_directory(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> OverlayResult<()> {
        self.atomic_cleanup(|| {
            let held = super::visit::Held::Directory(handle);
            let (_, _) = self.kernel_fence(mount, serial, held, false)?;
            self.close_kernel_directory_inner(self.held_directory(handle)?.directory)?;
            Ok(())
        })
    }
    /// The caller fenced this exact open handle. Detach any private store as
    /// one ownership transfer, so the caller can destroy arbitrarily many
    /// published pages after releasing the connection turn. No row sweep or
    /// terminal maintenance item runs here.
    pub(crate) fn close_kernel_directory_inner(
        &self,
        directory: KernelDirectory,
    ) -> OverlayResult<()> {
        let owner = directory.owner;
        {
            let mut state = self.open.borrow_mut();
            let exact = |held: &crate::open::DirectoryState| held.directory == directory;
            state.directories.remove(owner, exact)?;
            if !directory.caches_listing() {
                state.close_cookies(owner)?;
            }
        }
        self.file_ref(integer(directory.serial)?, false)
    }
}
/// Published replies one RELEASEDIR deletes in its own job, one maintenance
/// turn retires, and one publication on a rewound handle deletes below the
/// floor. The LIMIT of `sql::COOKIE_PAGES` is this value plus one, kept
/// equal by hand.
pub(crate) const INLINE_PAGES: usize = 8;
