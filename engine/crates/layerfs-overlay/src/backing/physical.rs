//! Read-only physical observations of one disposable SQLite file.
use crate::{OverlayError, OverlayResult};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::unix::fs::MetadataExt;
use std::{
    cell::Cell,
    fs::File,
    path::{Path, PathBuf},
};
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AllocationWork {
    pub attempts: u64,
    pub requested_bytes: u64,
    pub admitted_jobs: u64,
    pub refusals: u64,
    /// Calls reading descriptor and path identity; each uses two metadata calls.
    pub observations: u64,
    /// Full-device checks after a write I/O failure, never write admission.
    pub capacity_checks: u64,
    /// Retained diagnostic field; reservation removal leaves this zero.
    pub freelist_queries: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AllocationState {
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    /// Largest allocation actually observed; not a phase-local residency peak.
    pub high_water_allocated_bytes: u64,
    pub reserved_tail_bytes: u64,
    pub cleanup_headroom_bytes: u64,
    pub work: AllocationWork,
}
pub(crate) struct Allocation {
    file: File,
    #[cfg(not(windows))]
    device: u64,
    #[cfg(not(windows))]
    inode: u64,
    #[cfg(windows)]
    _directory: File,
    path: PathBuf,
    work: Cell<AllocationWork>,
    #[cfg(not(windows))]
    high_water: Cell<u64>,
}
/// A checked-closed SQLite file's retained physical identity handle. It has no
/// SQLite connection and performs only read-only observations, never sync.
pub struct ClosedFile {
    pub(crate) allocation: Allocation,
}
impl ClosedFile {
    /// Current size of the retained file, independently of physical block counts.
    #[cfg(windows)]
    pub fn logical_bytes(&self) -> OverlayResult<u64> {
        self.allocation.logical_bytes()
    }
    pub fn allocation(&self) -> OverlayResult<AllocationState> {
        self.allocation.state()
    }
    pub fn allocation_work(&self) -> AllocationWork {
        self.allocation.work()
    }
}
impl Allocation {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn new(file: File, path: &Path) -> OverlayResult<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(OverlayError::Invalid("allocation file identity"));
        }
        Ok(Self {
            file,
            device: meta.dev(),
            inode: meta.ino(),
            path: path.to_owned(),
            work: Cell::new(AllocationWork::default()),
            high_water: Cell::new(meta.blocks().saturating_mul(512)),
        })
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn state(&self) -> OverlayResult<AllocationState> {
        let mut work = self.work.get();
        work.observations = work.observations.saturating_add(1);
        self.work.set(work);
        let meta = self.file.metadata()?;
        let path = std::fs::symlink_metadata(&self.path)?;
        if !path.is_file() || path.dev() != meta.dev() || path.ino() != meta.ino() {
            return Err(OverlayError::Invalid("allocation path identity"));
        }
        if meta.dev() != self.device || meta.ino() != self.inode || meta.nlink() != 1 {
            return Err(OverlayError::Invalid("allocation file identity"));
        }
        let allocated = meta
            .blocks()
            .checked_mul(512)
            .ok_or(OverlayError::Invalid("allocation size"))?;
        self.high_water.set(self.high_water.get().max(allocated));
        Ok(AllocationState {
            logical_bytes: meta.len(),
            allocated_bytes: allocated,
            high_water_allocated_bytes: self.high_water.get(),
            reserved_tail_bytes: 0,
            cleanup_headroom_bytes: 0,
            work: self.work.get(),
        })
    }
    #[cfg(windows)]
    pub(crate) fn new(file: File, path: &Path, directory: File) -> OverlayResult<Self> {
        super::windows::check(&file, path)?;
        Ok(Self {
            file,
            _directory: directory,
            path: path.to_owned(),
            work: Cell::new(AllocationWork::default()),
        })
    }

    #[cfg(windows)]
    pub(super) fn logical_bytes(&self) -> OverlayResult<u64> {
        let mut work = self.work.get();
        work.observations = work.observations.saturating_add(1);
        self.work.set(work);
        super::windows::check(&self.file, &self.path)
    }

    /// A failed writing job must still check its backing even on a host
    /// without a physical block-count observation.
    pub(super) fn check_after_rollback(&self) -> OverlayResult<()> {
        #[cfg(windows)]
        {
            self.logical_bytes().map(drop)
        }
        #[cfg(not(windows))]
        {
            self.state().map(drop)
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    pub(crate) fn new(_file: File, _path: &Path) -> OverlayResult<Self> {
        Err(OverlayError::UnsupportedPlatform)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn state(&self) -> OverlayResult<AllocationState> {
        Err(OverlayError::UnsupportedPlatform)
    }
    pub(crate) fn work(&self) -> AllocationWork {
        self.work.get()
    }
    /// Bytes the descriptor's filesystem still offers this process.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[allow(clippy::useless_conversion)]
    fn device_available(&self) -> OverlayResult<u64> {
        let filesystem = nix::sys::statvfs::fstatvfs(&self.file)
            .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        Ok(u64::from(filesystem.blocks_available())
            .saturating_mul(u64::from(filesystem.fragment_size())))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn device_available(&self) -> OverlayResult<u64> {
        Err(OverlayError::UnsupportedPlatform)
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn device_full(&self) -> OverlayResult<bool> {
        self.state()?;
        let mut work = self.work.get();
        work.capacity_checks = work.capacity_checks.saturating_add(1);
        self.work.set(work);
        let filesystem = nix::sys::statvfs::fstatvfs(&self.file)
            .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        // Do not translate quota/size-limit/read/corruption failures. The
        // descriptor's filesystem must have no available blocks. ext4 may
        // still count reserved/internal blocks in blocks_free at real ENOSPC;
        // those are not ordinary writable capacity. Retain the original cause.
        Ok(filesystem.blocks_available() == 0)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn device_full(&self) -> OverlayResult<bool> {
        Err(OverlayError::UnsupportedPlatform)
    }
}

impl crate::Overlay {
    /// Whether this file can grow by less than `bytes`: its device offers
    /// fewer, or an explicit page quota leaves fewer counting the free pages
    /// the file would reuse. An observation, never admission of a write.
    pub fn space_below(&self, bytes: u64) -> OverlayResult<bool> {
        if self.allocation.device_available()? < bytes {
            return Ok(true);
        }
        let Some(quota) = self.profile().explicit_page_quota else {
            return Ok(false);
        };
        let (pages, free) = self.pages()?;
        let room = u64::from(quota).saturating_sub(pages).saturating_add(free);
        Ok(room.saturating_mul(self.profile().page_size.unsigned_abs()) < bytes)
    }
}

impl AllocationWork {
    /// Cumulative observations since a prior snapshot of the same owner.
    pub fn since(self, before: Self) -> Self {
        Self {
            attempts: self.attempts.saturating_sub(before.attempts),
            requested_bytes: self.requested_bytes.saturating_sub(before.requested_bytes),
            admitted_jobs: self.admitted_jobs.saturating_sub(before.admitted_jobs),
            refusals: self.refusals.saturating_sub(before.refusals),
            observations: self.observations.saturating_sub(before.observations),
            capacity_checks: self.capacity_checks.saturating_sub(before.capacity_checks),
            freelist_queries: self
                .freelist_queries
                .saturating_sub(before.freelist_queries),
        }
    }
    pub fn accumulate(&mut self, delta: Self) {
        self.attempts = self.attempts.saturating_add(delta.attempts);
        self.requested_bytes = self.requested_bytes.saturating_add(delta.requested_bytes);
        self.admitted_jobs = self.admitted_jobs.saturating_add(delta.admitted_jobs);
        self.refusals = self.refusals.saturating_add(delta.refusals);
        self.observations = self.observations.saturating_add(delta.observations);
        self.capacity_checks = self.capacity_checks.saturating_add(delta.capacity_checks);
        self.freelist_queries = self.freelist_queries.saturating_add(delta.freelist_queries);
    }
}
