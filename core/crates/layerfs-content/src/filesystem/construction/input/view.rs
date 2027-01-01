//! One private operation view for legacy resident rows and streamed directories.
use super::{
    DirectoryChangeLookup, DirectoryChangeSource, DirectoryHeader, DirectoryHeaderSource,
    DirectoryRowSource, InodeRowSource, PreparedDirectoryStreams, PreparedRows, SerialRowSource,
};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::{
    DirectoryUpdate, FilesystemResources, FilesystemRootId, InodeScope, PathName,
};
use crate::object::inode_leaf::InodeValue;

/// Borrow the public input directly. Only directory access and batched
/// lookups differ between the two sources.
pub(crate) enum OperationInput<'a> {
    Resident(&'a dyn PreparedRows),
    Streamed(&'a dyn PreparedDirectoryStreams),
}

impl OperationInput<'_> {
    pub fn base(&self) -> Option<FilesystemRootId> {
        match self {
            Self::Resident(rows) => rows.base(),
            Self::Streamed(rows) => rows.base(),
        }
    }
    pub fn scope(&self) -> InodeScope {
        match self {
            Self::Resident(rows) => rows.scope(),
            Self::Streamed(rows) => rows.scope(),
        }
    }
    pub fn root_serial(&self) -> u64 {
        match self {
            Self::Resident(rows) => rows.root_serial(),
            Self::Streamed(rows) => rows.root_serial(),
        }
    }
    pub fn resources(&self) -> FilesystemResources {
        match self {
            Self::Resident(rows) => rows.resources(),
            Self::Streamed(rows) => rows.resources(),
        }
    }
    pub fn directory_rows(&self) -> usize {
        match self {
            Self::Resident(rows) => rows.directory_rows(),
            Self::Streamed(rows) => rows.directory_rows(),
        }
    }
    pub fn inode_rows(&self) -> usize {
        match self {
            Self::Resident(rows) => rows.inode_rows(),
            Self::Streamed(rows) => rows.inode_rows(),
        }
    }
    pub fn new_rows(&self) -> usize {
        match self {
            Self::Resident(rows) => rows.new_rows(),
            Self::Streamed(rows) => rows.new_rows(),
        }
    }
    pub fn inodes(&self) -> ContentResult<Box<dyn InodeRowSource + '_>> {
        match self {
            Self::Resident(rows) => rows.inodes(),
            Self::Streamed(rows) => rows.inodes(),
        }
    }
    pub fn new_inodes(&self) -> ContentResult<Box<dyn SerialRowSource + '_>> {
        match self {
            Self::Resident(rows) => rows.new_inodes(),
            Self::Streamed(rows) => rows.new_inodes(),
        }
    }
    pub fn value_for(&self, serial: u64) -> ContentResult<Option<InodeValue>> {
        match self {
            Self::Resident(rows) => rows.value_for(serial),
            Self::Streamed(rows) => rows.value_for(serial),
        }
    }
    pub fn new_position(&self, serial: u64) -> ContentResult<Option<usize>> {
        match self {
            Self::Resident(rows) => rows.new_position(serial),
            Self::Streamed(rows) => rows.new_position(serial),
        }
    }
    pub fn is_new(&self, serial: u64) -> ContentResult<bool> {
        match self {
            Self::Resident(rows) => rows.is_new(serial),
            Self::Streamed(rows) => rows.is_new(serial),
        }
    }
    pub fn values_for(&self, serials: &[u64]) -> ContentResult<Vec<Option<InodeValue>>> {
        match self {
            Self::Resident(rows) => serials.iter().map(|s| rows.value_for(*s)).collect(),
            Self::Streamed(rows) => rows.values_for(serials),
        }
    }
    pub fn are_new(&self, serials: &[u64]) -> ContentResult<Vec<bool>> {
        match self {
            Self::Resident(_) => serials.iter().map(|s| self.is_new(*s)).collect(),
            Self::Streamed(rows) => rows.are_new(serials),
        }
    }
    pub fn directories(&self) -> ContentResult<OperationDirectories<'_>> {
        Ok(match self {
            Self::Resident(rows) => OperationDirectories::Resident(rows.directories()?),
            Self::Streamed(rows) => {
                OperationDirectories::Streamed(*rows, rows.directory_headers()?)
            }
        })
    }
    pub fn directory_for(&self, parent: u64) -> ContentResult<Option<DirectoryRow<'_>>> {
        match self {
            Self::Resident(rows) => Ok(rows.directory_for(parent)?.map(DirectoryRow::resident)),
            Self::Streamed(rows) => {
                let header = rows.directory_header(parent)?;
                if header.is_some_and(|header| header.parent != parent) {
                    return Err(ContentError::InvalidRecord("directory header lookup"));
                }
                Ok(header.map(|header| DirectoryRow {
                    header,
                    changes: Changes::Streamed(*rows),
                }))
            }
        }
    }
}

/// Each pass owns just the source cursor, without boxing a second adapter.
pub(crate) enum OperationDirectories<'a> {
    Resident(Box<dyn DirectoryRowSource + 'a>),
    Streamed(
        &'a dyn PreparedDirectoryStreams,
        Box<dyn DirectoryHeaderSource + 'a>,
    ),
}

impl<'a> OperationDirectories<'a> {
    pub fn next_row(&mut self) -> ContentResult<Option<DirectoryRow<'a>>> {
        match self {
            Self::Resident(rows) => Ok(rows.next_row()?.map(DirectoryRow::resident)),
            Self::Streamed(input, headers) => Ok(headers.next_row()?.map(|header| DirectoryRow {
                header,
                changes: Changes::Streamed(*input),
            })),
        }
    }
}

type ChangeIterator<'a> = Box<dyn Iterator<Item = ContentResult<(PathName, Option<u64>)>> + 'a>;

enum Changes<'a> {
    Resident(Vec<(PathName, Option<u64>)>),
    Streamed(&'a dyn PreparedDirectoryStreams),
}
pub(crate) struct DirectoryRow<'a> {
    pub header: DirectoryHeader,
    changes: Changes<'a>,
}
impl DirectoryRow<'_> {
    fn resident(row: DirectoryUpdate) -> Self {
        Self {
            header: DirectoryHeader {
                parent: row.parent,
                change_rows: row.changes.len() as u64,
            },
            changes: Changes::Resident(row.changes),
        }
    }
    pub fn is_streamed(&self) -> bool {
        matches!(self.changes, Changes::Streamed(_))
    }
    pub fn binding_for(&self, name: &PathName) -> ContentResult<DirectoryChangeLookup> {
        let result = match &self.changes {
            Changes::Resident(changes) => changes
                .binary_search_by(|(key, _)| key.cmp(name))
                .ok()
                .map_or(DirectoryChangeLookup::Unchanged, |index| {
                    match changes[index].1 {
                        Some(serial) => DirectoryChangeLookup::Bound(serial),
                        None => DirectoryChangeLookup::Removed,
                    }
                }),
            Changes::Streamed(source) => source.directory_change(self.header.parent, name)?,
        };
        if matches!(result, DirectoryChangeLookup::Bound(serial) if !super::serial_in_range(serial))
        {
            return Err(ContentError::InvalidRecord("inode serial"));
        }
        Ok(result)
    }
    pub fn changes(&self) -> ContentResult<ChangeIterator<'_>> {
        let source = match &self.changes {
            Changes::Resident(changes) => return Ok(Box::new(changes.iter().cloned().map(Ok))),
            Changes::Streamed(source) => source.directory_changes(self.header.parent)?,
        };
        Ok(Box::new(CheckedChanges {
            source,
            remaining: self.header.change_rows,
            previous: None,
            ended: false,
        }))
    }
    pub fn check_header(&self) -> ContentResult<()> {
        if self.header.parent == 0 {
            return Err(ContentError::InvalidRecord("directory parent"));
        }
        if let Changes::Streamed(source) = &self.changes {
            if source.directory_header(self.header.parent)? != Some(self.header) {
                return Err(ContentError::InvalidRecord("directory header lookup"));
            }
        } else if let Changes::Resident(changes) = &self.changes {
            if changes.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
                return Err(ContentError::NonCanonicalOrdering);
            }
            if changes
                .iter()
                .any(|(_, binding)| binding.is_some_and(|serial| !super::serial_in_range(serial)))
            {
                return Err(ContentError::InvalidRecord("inode serial"));
            }
        }
        Ok(())
    }
    pub fn check_point(&self, name: &PathName, binding: Option<u64>) -> ContentResult<()> {
        if matches!(&self.changes, Changes::Streamed(_)) {
            let expected =
                binding.map_or(DirectoryChangeLookup::Removed, DirectoryChangeLookup::Bound);
            if self.binding_for(name)? != expected {
                return Err(ContentError::InvalidRecord("directory change lookup"));
            }
        }
        Ok(())
    }
}

struct CheckedChanges<'a> {
    source: Box<dyn DirectoryChangeSource + 'a>,
    remaining: u64,
    previous: Option<PathName>,
    ended: bool,
}
impl Iterator for CheckedChanges<'_> {
    type Item = ContentResult<(PathName, Option<u64>)>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        let row = self.source.next_row();
        let result = match row {
            Err(error) => Err(error),
            Ok(None) => {
                self.ended = true;
                return (self.remaining != 0).then_some(Err(ContentError::InvalidRecord(
                    "directory change row count",
                )));
            }
            Ok(Some((name, binding))) => {
                if self.remaining == 0 {
                    Err(ContentError::InvalidRecord("directory change row count"))
                } else if self
                    .previous
                    .as_ref()
                    .is_some_and(|previous| previous >= &name)
                {
                    Err(ContentError::NonCanonicalOrdering)
                } else if binding.is_some_and(|serial| !super::serial_in_range(serial)) {
                    Err(ContentError::InvalidRecord("inode serial"))
                } else {
                    self.remaining -= 1;
                    self.previous = Some(name.clone());
                    Ok((name, binding))
                }
            }
        };
        if result.is_err() {
            self.ended = true;
        }
        Some(result)
    }
}
