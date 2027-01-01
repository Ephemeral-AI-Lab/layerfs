//! Bounded logical reads: one operation loads the checked root once and reuses
//! its scope and inode table for every batch of inodes.

use crate::error::ContentResult;
use crate::filesystem::root::{FilesystemRoot, FilesystemRootId};
use crate::filesystem::tree::inode::read::{lookup_many, InodeReadWork, InodeTable};
use crate::object::inode_leaf::InodeValue;
use crate::object::AuthenticatedObjects;

/// One resolved inode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Resolved {
    /// Inode serial.
    pub serial: u64,
    /// Typed value.
    pub value: InodeValue,
}

/// One bounded listing page.
pub use crate::filesystem::tree::directory::read::ListingPage as DirectoryListing;

/// A checked filesystem root bound to its reader for one operation.
pub struct FilesystemRead<'a> {
    reader: &'a dyn AuthenticatedObjects,
    root: FilesystemRoot,
}

impl<'a> FilesystemRead<'a> {
    /// Loads and checks one root.
    pub fn new(
        reader: &'a dyn AuthenticatedObjects,
        root: FilesystemRootId,
    ) -> ContentResult<Self> {
        let canonical = reader.read_canonical_shared(root.0)?;
        Ok(Self {
            reader,
            root: FilesystemRoot::decode(&canonical)?,
        })
    }

    /// The checked root this reader walks.
    pub const fn root(&self) -> FilesystemRoot {
        self.root
    }

    /// Resolves several inode serials, sharing each level's wave.
    pub fn lookup_inodes(&self, serials: &[u64]) -> ContentResult<Vec<Option<InodeValue>>> {
        lookup_many(
            self.reader,
            InodeTable {
                root: self.root.inode_table(),
                root_serial: self.root.root_inode().serial(),
            },
            serials,
            &mut InodeReadWork::default(),
        )
    }
}
