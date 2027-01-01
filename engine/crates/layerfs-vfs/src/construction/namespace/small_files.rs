//! The small new files of one captured inode page, read several to a job.
use super::records::{Facts, Shared};
use crate::{OverlayCapturedNamespace, OverlayOperationRecords};
use layerfs_content::{ConstructionPolicy, ContentError, ContentResult};
use layerfs_overlay::{Inode, InodeKind, READ_WINDOW};
use std::collections::VecDeque;

/// Files of one job. The Workspace lock is held for no more of them at a time.
const GROUP_FILES: usize = 32;
/// The largest file that is read with others: a quarter of a job's bytes. It
/// must also be one that is stored whole.
const SMALL: u64 = READ_WINDOW as u64 / 4;

/// A new file's serial and its complete bytes, when they were read.
type Read = (u64, Option<Vec<u8>>);

/// The files of one page that are read together and the bytes of the group that
/// was read last: at most one [`READ_WINDOW`] of them is resident.
#[derive(Default)]
pub(super) struct SmallFiles {
    groups: VecDeque<Vec<(u64, u64)>>,
    read: VecDeque<Read>,
}
impl SmallFiles {
    /// Groups the live files of a page that the base does not hold and that are
    /// small. A group ends at an inode that is not one of them and has rows its
    /// statement would have to pass over; a directory and an empty file have
    /// none.
    pub fn of(rows: &[Inode], facts: Facts, policy: ConstructionPolicy) -> Self {
        let limit = policy.small_file_threshold_bytes().min(SMALL + 1);
        let mut groups: VecDeque<Vec<(u64, u64)>> = VecDeque::new();
        let (mut open, mut bytes) = (false, 0);
        for inode in rows {
            let small = inode.kind == InodeKind::File
                && inode.nlink != 0
                && (1..limit).contains(&inode.size)
                && inode.serial != facts.root_serial
                && facts.reader.created_above(inode.born);
            if !small {
                open &= inode.kind == InodeKind::Directory
                    || (inode.kind == InodeKind::File && inode.size == 0);
                continue;
            }
            let file = (inode.serial, inode.size);
            match groups.back_mut() {
                Some(group)
                    if open
                        && group.len() < GROUP_FILES
                        && bytes + inode.size <= READ_WINDOW as u64 =>
                {
                    bytes += inode.size;
                    group.push(file);
                }
                _ => {
                    (open, bytes) = (true, inode.size);
                    groups.push_back(vec![file]);
                }
            }
        }
        Self {
            groups,
            read: VecDeque::new(),
        }
    }
    /// The complete bytes of the new file `serial`, asked in serial order, with
    /// one job for the first file of each group. None for a file its captured
    /// runs must give.
    pub fn take<
        P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    >(
        &mut self,
        provider: &P,
        shared: &Shared<'_, P, B>,
        facts: Facts,
        serial: u64,
    ) -> ContentResult<Option<Vec<u8>>> {
        let first = |group: &Vec<(u64, u64)>| group.first().is_some_and(|file| file.0 == serial);
        if self.groups.front().is_some_and(first) {
            let group = self.groups.pop_front().unwrap_or_default();
            shared.borrow().ready()?;
            let read = provider
                .captured_small_files(facts.reader, &group)
                .map_err(|original| shared.borrow_mut().original(original))?;
            if read.len() != group.len() {
                return Err(ContentError::InvalidRecord("captured small file group"));
            }
            self.read = group.iter().map(|file| file.0).zip(read).collect();
        }
        match self.read.front() {
            Some((next, _)) if *next == serial => {
                Ok(self.read.pop_front().and_then(|(_, bytes)| bytes))
            }
            _ => Ok(None),
        }
    }
}
