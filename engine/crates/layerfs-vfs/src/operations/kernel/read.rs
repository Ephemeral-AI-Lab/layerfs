//! READ and READLINK as one owner visit that records nothing. The visit
//! copies the window's local bytes inside its job and names the base root
//! every other byte belongs to. Its request then reads those bytes, if there
//! are any, from the Store outside the owner and replies. The request holds
//! no source, reader or lease: nothing is released after the reply, and no
//! install, revoke or close waits for it. The reply is the file as it stood
//! at the visit, over the one base root the visit named.
use crate::{
    operations::file::read::{file_window, inherited_window},
    view::link_target,
    BaseView, Refusal, Workspace, WorkspaceResult,
};
use layerfs_content::{
    object::inode_leaf::{InodeKind as BaseKind, InodeValue},
    ContentError, SharedSlice,
};
use layerfs_overlay::{InodeKind, KernelMount, LocalRead, Overlay, OverlayError, OverlayResult};
use std::{fmt, sync::Arc};

/// One READ or READLINK as one read-only owner job.
#[derive(Clone)]
pub struct KernelDataVisit {
    mount: KernelMount,
    serial: u64,
    handle: Option<u64>,
    offset: u64,
    length: u32,
    resident: BaseView,
}
/// What the visit found, as plain values its request owns.
#[derive(Clone, Debug)]
pub struct KernelWindow {
    /// The base root every inherited byte of the window belongs to: the
    /// Workspace's base at the visit, or the root an unlinked file retains.
    pub root: [u8; 32],
    /// The local part of the window. None: the inode has no local row.
    pub local: Option<LocalRead>,
    /// With no local row: the base inode, when memory answered it in the job.
    pub base: Option<InodeValue>,
    /// And that regular file's length, when memory remembered it.
    pub length: Option<u64>,
    /// A resident whole-file payload (`<= 64 KiB`) answered directly inside
    /// the owner visit without acquiring a Store reader: a slice of the
    /// cached body, which this window keeps alive while it lives (#393). It is
    /// the whole window of a file without local rows and of a changed file the
    /// span its rows leave to the base.
    resident_data: Option<SharedSlice>,
    /// Any non-residency content error observed while checking the resident
    /// whole-file payload, propagated by `finish` instead of swallowed.
    resident_error: Option<ContentError>,
}
impl fmt::Debug for KernelDataVisit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KernelDataVisit")
            .field("mount", &self.mount)
            .field("serial", &self.serial)
            .field("handle", &self.handle)
            .field("offset", &self.offset)
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}
impl Workspace {
    /// `resident` answers from memory only. No I/O here. A READ names its
    /// descriptor; a READLINK names none and is served under the kernel's
    /// lookup reference.
    pub fn kernel_data_visit(
        &self,
        resident: Arc<crate::CanonicalClient>,
        mount: KernelMount,
        serial: u64,
        handle: Option<u64>,
        offset: u64,
        length: u32,
    ) -> WorkspaceResult<KernelDataVisit> {
        let base = self.base()?;
        if mount.engine() != self.route().engine()
            || mount.root_serial() != base.root().root_inode().serial()
        {
            return Err(OverlayError::Stale.into());
        }
        Ok(KernelDataVisit {
            mount,
            serial,
            handle,
            offset,
            length,
            resident: base.with_client(resident),
        })
    }
}
impl KernelDataVisit {
    pub const fn mount(&self) -> KernelMount {
        self.mount
    }

    /// The visit always decides: what memory does not answer about the base
    /// is left to the one read that follows outside the owner.
    pub fn perform(&self, db: &Overlay) -> OverlayResult<KernelWindow> {
        let (root, local) = db.read_kernel_visit(
            self.mount,
            self.serial,
            self.handle,
            self.offset,
            self.length,
        )?;
        Ok(self.build_window(root, local))
    }

    /// Concurrent fast path for untouched, orphan-free READ / READLINK visits.
    pub fn try_perform_concurrent(
        &self,
        view: &layerfs_overlay::ConcurrentView,
    ) -> Option<OverlayResult<KernelWindow>> {
        let (root, local) =
            match view.try_read_kernel_visit(self.mount, self.serial, self.handle)? {
                Ok(pair) => pair,
                Err(err) => return Some(Err(err)),
            };
        Some(Ok(self.build_window(root, local)))
    }

    fn build_window(&self, root: [u8; 32], local: Option<LocalRead>) -> KernelWindow {
        let own = self.resident.identity().0.to_bytes() == root;
        let (base, mut length) = if local.is_none() && own {
            self.resident.value_and_length(self.serial)
        } else {
            (None, None)
        };
        // The one base range the window needs, when it is a resident body's:
        // the window itself, or what a changed file's rows leave of it.
        let wanted = match &local {
            None => base
                .filter(|_| length.is_none_or(|end| self.offset < end))
                .map(|value| (value, self.offset, self.length)),
            Some(local) => local
                .span
                .filter(|_| own && local.kind == InodeKind::File && local.references.is_empty())
                .and_then(|(from, to)| {
                    let value = self.resident.inode(self.serial).ok()?.value;
                    Some((value, from, u32::try_from(to - from).ok()?))
                }),
        };
        let (mut resident_data, mut resident_error) = (None, None);
        if let Some((value, offset, bytes)) = wanted {
            match self
                .resident
                .resident_whole_file(self.serial, value, offset, bytes)
            {
                Ok(Some((slice, total))) => {
                    resident_data = Some(slice);
                    length = local.is_none().then_some(total);
                }
                Ok(None) => {}
                Err(err) => resident_error = Some(err),
            }
        }
        KernelWindow {
            root,
            local,
            base,
            length,
            resident_data,
            resident_error,
        }
    }
}
/// The reply's bytes and, for a regular file, the logical length of their view.
type WindowBytes = (SharedSlice, Option<u64>);

const NO_BASE: ContentError = ContentError::InvalidRecord("kernel window without its base");
impl KernelWindow {
    fn kind(&self) -> Option<InodeKind> {
        match (&self.local, self.base) {
            (Some(local), _) => Some(local.kind),
            (None, Some(value)) => Some(match value.kind {
                BaseKind::RegularFile => InodeKind::File,
                BaseKind::Directory => InodeKind::Directory,
                BaseKind::Symlink => InodeKind::Symlink,
            }),
            (None, None) => None,
        }
    }
    /// A READ of anything but a regular file and a READLINK of anything but
    /// a symlink are refused.
    fn refusal(&self, link: bool) -> Option<Refusal> {
        match (self.kind()?, link) {
            (InodeKind::File, false) | (InodeKind::Symlink, true) => None,
            (InodeKind::Directory, false) => Some(Refusal::IsDirectory),
            _ => Some(Refusal::Invalid),
        }
    }
    /// The reply itself, when the visit decided every byte of a file window.
    pub fn whole(&self, link: bool) -> Option<&[u8]> {
        match &self.local {
            Some(local)
                if !link
                    && local.kind == InodeKind::File
                    && local.span.is_none()
                    && local.references.is_empty() =>
            {
                Some(&local.data)
            }
            None if !link => self.resident_data.as_ref().map(SharedSlice::as_slice),
            _ => None,
        }
    }
    /// Whether the reply needs the base: an inherited byte, a byte a reference
    /// range supplies, or a fact the visit could not take from memory. A refusal, a window decided locally
    /// and a window at or beyond a known end of file need nothing.
    pub fn inherits(&self, offset: u64, link: bool) -> bool {
        match (&self.local, self.base) {
            (None, None) => true,
            _ if self.refusal(link).is_some() => false,
            (Some(local), _) => {
                self.resident_data.is_none()
                    && self.resident_error.is_none()
                    && (local.span.is_some() || !local.references.is_empty())
            }
            (None, Some(_)) => {
                link || (self.resident_data.is_none()
                    && self.resident_error.is_none()
                    && self.length.is_none_or(|length| offset < length))
            }
        }
    }
    /// The reply, or its refusal, as the bytes of one owned buffer; the
    /// request's reply takes the same window's body without that copy.
    /// `base` is the Workspace's base over an admitted Store reader and is
    /// required when the window `inherits`; it is read at the root the visit
    /// named, never at a later one.
    pub fn finish(
        self,
        base: Option<&BaseView>,
        serial: u64,
        offset: u64,
        length: u32,
        link: bool,
    ) -> WorkspaceResult<Result<Vec<u8>, Refusal>> {
        self.finish_with_len(base, serial, offset, length, link)
            .map(|answer| answer.map(|(bytes, _)| bytes.as_slice().to_vec()))
    }

    /// The bytes and, for a regular file, the logical length of their view.
    /// The bytes are one body: a resident whole-file slice, which the cache
    /// shares (#393); or bytes this reply owns, among them a chunked range,
    /// whose chunks a single-slice reply assembles.
    pub(crate) fn finish_with_len(
        mut self,
        base: Option<&BaseView>,
        serial: u64,
        offset: u64,
        length: u32,
        link: bool,
    ) -> WorkspaceResult<Result<WindowBytes, Refusal>> {
        let base = base.map(|base| base.at(self.root)).transpose()?;
        let base = base.as_deref();
        if self.local.is_none() && self.base.is_none() {
            self.base = match base.ok_or(NO_BASE)?.inode(serial) {
                Ok(found) => Some(found.value),
                // No local row and no inode at the root the visit named: an
                // install dropped the serial the kernel still holds.
                Err(ContentError::PathNotFound) => return Err(OverlayError::Stale.into()),
                Err(error) => return Err(error.into()),
            };
        }
        if let Some(refusal) = self.refusal(link) {
            return Ok(Err(refusal));
        }
        if !link {
            if let Some(err) = self.resident_error {
                return Err(err.into());
            }
            if let Some(data) = self.resident_data {
                return Ok(Ok(match self.local {
                    None => (data, self.length),
                    Some(local) => {
                        let logical_len = local.size;
                        (inherited_window(local, data)?, Some(logical_len))
                    }
                }));
            }
        }
        Ok(Ok(match (self.local, self.base, link) {
            (Some(local), _, false) => {
                let logical_len = local.size;
                let data = file_window(base, serial, local)?;
                (data, Some(logical_len))
            }
            (Some(local), _, true) => (
                link_target(base, serial, local)?.as_bytes().to_vec().into(),
                None,
            ),
            (None, _, true) => (
                base.ok_or(NO_BASE)?
                    .readlink(serial)?
                    .as_bytes()
                    .to_vec()
                    .into(),
                None,
            ),
            (None, Some(value), false) => match base {
                Some(base) => {
                    let plan = base.plan_file(serial, value, offset, length)?;
                    (plan.shared()?, Some(plan.logical_len()))
                }
                None if self.length.is_some_and(|end| offset >= end) => {
                    (Vec::new().into(), self.length)
                }
                None => return Err(NO_BASE.into()),
            },
            (None, None, false) => return Err(NO_BASE.into()),
        }))
    }
}
