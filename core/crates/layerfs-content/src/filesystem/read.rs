//! Bounded logical reads: resolve, stat, list, readlink and attribute lookup.
//!
//! One operation loads the checked root once, reuses its scope and inode table,
//! and descends each demand with the shared batch readers. A resolve walks one
//! path component at a time and never loads the whole inode table; listing is
//! bounded by count and bytes and resumes from the last delivered name.

use crate::error::{ContentError, ContentResult};
use crate::filesystem::limits::MAXIMUM_ATTRIBUTE_KEYS;
use crate::filesystem::name::path::{LogicalPath, PathName};
use crate::filesystem::name::symlink::SymlinkTarget;
use crate::filesystem::root::{FilesystemRoot, FilesystemRootId};
use crate::filesystem::tree::attribute::keys::AttributeKey;
use crate::filesystem::tree::attribute::portable::PortableMetadata;
use crate::filesystem::tree::attribute::read::{read_portable, AttributeReadWork};
use crate::filesystem::tree::directory::read::{
    list_after, lookup_counted as directory_lookup_counted, lookup_many as directory_lookup_many,
    DirectoryReadWork, ListingPage,
};
use crate::filesystem::tree::inode::read::{
    lookup as inode_lookup, lookup_many, InodeReadWork, InodeTable,
};
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Work one logical read performed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FilesystemReadWork {
    /// Directory pages read.
    pub directory: DirectoryReadWork,
    /// Inode pages read.
    pub inode: InodeReadWork,
    /// Attribute pages and values read.
    pub attributes: AttributeReadWork,
}

/// One resolved inode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Resolved {
    /// Inode serial.
    pub serial: u64,
    /// Typed value.
    pub value: InodeValue,
}

/// One checked stat result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stat {
    /// Inode kind.
    pub kind: InodeKind,
    /// Derived namespace reference count.
    pub namespace_ref_count: u64,
    /// Content root of the inode.
    pub content_root: ObjectId,
    /// Metadata of the inode: an attribute root or the inline portable value.
    pub metadata_root: crate::object::inode_leaf::InodeMetadata,
}

impl From<InodeValue> for Stat {
    fn from(value: InodeValue) -> Self {
        Self {
            kind: value.kind,
            namespace_ref_count: value.namespace_ref_count,
            content_root: value.content_root,
            metadata_root: value.metadata_root,
        }
    }
}

/// One bounded listing page.
pub use crate::filesystem::tree::directory::read::ListingPage as DirectoryListing;

/// A checked filesystem root bound to its reader for one operation.
pub struct FilesystemRead<'a> {
    reader: &'a dyn AuthenticatedObjects,
    root: FilesystemRoot,
    work: FilesystemReadWork,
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
            work: FilesystemReadWork::default(),
        })
    }

    /// The checked root this reader walks.
    pub const fn root(&self) -> FilesystemRoot {
        self.root
    }

    /// Work performed so far.
    pub const fn work(&self) -> FilesystemReadWork {
        self.work
    }

    /// Resolves one canonical path to its inode.
    pub fn resolve(&mut self, path: &LogicalPath) -> ContentResult<Resolved> {
        let table = self.table();
        let mut serial = self.root.root_inode().serial();
        let mut value = self.inode(table, serial)?;
        for component in path.components() {
            if value.kind != InodeKind::Directory {
                return Err(ContentError::InvalidRecord(
                    "path component is not a directory",
                ));
            }
            let name = PathName::from_bytes(component)?;
            // The walk charges the directory pages it reads. Resolving a path is
            // directory work, and the uncounted `lookup` wrapper used to throw its
            // `DirectoryReadWork` away, so a reader could stat a whole path and
            // report `directory.pages_read = 0`.
            // A name no directory binds is a **logical** absence, not a provider
            // one. Reporting it as `MissingObject` made "this path does not
            // exist" and "the provider does not hold an object this tree names"
            // the same answer, which `object::access`, `cas::provider` and
            // `error::MissingObject` all say they must not be.
            serial = directory_lookup_counted(
                self.reader,
                crate::filesystem::tree::pages::finish::DirectoryRoot(value.content_root),
                &name,
                &mut self.work.directory,
            )?
            .map(|(_, serial)| serial)
            .ok_or(ContentError::PathNotFound)?;
            value = self.inode(table, serial)?;
        }
        Ok(Resolved { serial, value })
    }

    /// Resolves a child from a stable parent identity, independent of its path.
    pub fn resolve_child(&mut self, parent: u64, name: &PathName) -> ContentResult<Resolved> {
        let table = self.table();
        let directory = self.inode(table, parent)?;
        if directory.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        let serial = directory_lookup_counted(
            self.reader,
            crate::filesystem::tree::pages::finish::DirectoryRoot(directory.content_root),
            name,
            &mut self.work.directory,
        )?
        .map(|(_, serial)| serial)
        .ok_or(ContentError::PathNotFound)?;
        Ok(Resolved {
            serial,
            value: self.inode(table, serial)?,
        })
    }

    /// Reads a stable inode identity in this immutable filesystem root.
    pub fn resolve_inode(&mut self, serial: u64) -> ContentResult<Resolved> {
        Ok(Resolved {
            serial,
            value: self.inode(self.table(), serial)?,
        })
    }

    /// Stats one canonical path.
    pub fn stat(&mut self, path: &LogicalPath) -> ContentResult<Stat> {
        Ok(self.resolve(path)?.value.into())
    }

    /// Lists one directory, bounded by count and bytes.
    pub fn list(
        &mut self,
        path: &LogicalPath,
        after: Option<&PathName>,
        max_entries: usize,
        max_bytes: usize,
    ) -> ContentResult<ListingPage> {
        let resolved = self.resolve(path)?;
        if resolved.value.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        let page = list_after(
            self.reader,
            crate::filesystem::tree::pages::finish::DirectoryRoot(resolved.value.content_root),
            after,
            max_entries,
            max_bytes,
            &mut self.work.directory,
        )?;
        Ok(page)
    }

    /// Lists an inherited directory after a Workspace has moved its binding.
    pub fn list_inode(
        &mut self,
        serial: u64,
        after: Option<&PathName>,
        max_entries: usize,
        max_bytes: usize,
    ) -> ContentResult<ListingPage> {
        let directory = self.resolve_inode(serial)?.value;
        if directory.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        list_after(
            self.reader,
            crate::filesystem::tree::pages::finish::DirectoryRoot(directory.content_root),
            after,
            max_entries,
            max_bytes,
            &mut self.work.directory,
        )
    }

    /// Resolves several names inside one directory, sharing each level's wave.
    pub fn lookup_names(
        &mut self,
        path: &LogicalPath,
        names: &[PathName],
    ) -> ContentResult<Vec<Option<u64>>> {
        let resolved = self.resolve(path)?;
        if resolved.value.kind != InodeKind::Directory {
            return Err(ContentError::WrongLogicalRole);
        }
        Ok(directory_lookup_many(
            self.reader,
            crate::filesystem::tree::pages::finish::DirectoryRoot(resolved.value.content_root),
            names,
            &mut self.work.directory,
        )?
        .into_iter()
        .collect())
    }

    /// Resolves several inode serials, sharing each level's wave.
    pub fn lookup_inodes(&mut self, serials: &[u64]) -> ContentResult<Vec<Option<InodeValue>>> {
        let table = self.table();
        lookup_many(self.reader, table, serials, &mut self.work.inode)
    }

    /// Reads one symlink's stored target.
    pub fn readlink(&mut self, path: &LogicalPath) -> ContentResult<SymlinkTarget> {
        let resolved = self.resolve(path)?;
        if resolved.value.kind != InodeKind::Symlink {
            return Err(ContentError::WrongLogicalRole);
        }
        let canonical = self
            .reader
            .read_canonical_shared(resolved.value.content_root)?;
        SymlinkTarget::decode(&canonical)
    }

    /// Reads the typed portable mode and mtime of one inode.
    pub fn read_portable(&mut self, path: &LogicalPath) -> ContentResult<PortableMetadata> {
        let resolved = self.resolve(path)?;
        read_portable(
            self.reader,
            resolved.value.metadata_root,
            resolved.value.kind,
            &mut self.work.attributes,
        )
    }

    /// Reads portable metadata by identity in this immutable filesystem root.
    pub fn read_portable_inode(&mut self, serial: u64) -> ContentResult<PortableMetadata> {
        let value = self.resolve_inode(serial)?.value;
        read_portable(
            self.reader,
            value.metadata_root,
            value.kind,
            &mut self.work.attributes,
        )
    }

    /// Reads a symlink target by identity when its name has moved.
    pub fn readlink_inode(&mut self, serial: u64) -> ContentResult<SymlinkTarget> {
        let value = self.resolve_inode(serial)?.value;
        if value.kind != InodeKind::Symlink {
            return Err(ContentError::WrongLogicalRole);
        }
        SymlinkTarget::decode(&self.reader.read_canonical_shared(value.content_root)?)
    }

    /// Reads one attribute value with an explicit byte bound.
    pub fn read_attribute(
        &mut self,
        path: &LogicalPath,
        key: &AttributeKey,
        maximum_bytes: usize,
    ) -> ContentResult<Option<Vec<u8>>> {
        let resolved = self.resolve(path)?;
        let Some(root) = resolved.value.metadata_root.root() else {
            return resolved
                .value
                .metadata_root
                .inline_value(key, resolved.value.kind);
        };
        crate::filesystem::tree::attribute::read::read_opaque(
            self.reader,
            root,
            key,
            maximum_bytes,
            &mut self.work.attributes,
        )
    }

    /// Lists the attribute keys of one inode in order, within a declared bound.
    ///
    /// The listing is bounded twice: a key beyond
    /// [`MAXIMUM_ATTRIBUTE_KEYS`](crate::filesystem::limits::MAXIMUM_ATTRIBUTE_KEYS)
    /// is refused rather than collected, so one inode cannot make this call own an
    /// unbounded name set, and the pages it walks are charged to the reader's own
    /// work.
    pub fn attribute_keys(&mut self, path: &LogicalPath) -> ContentResult<Vec<AttributeKey>> {
        let resolved = self.resolve(path)?;
        let Some(root) = resolved.value.metadata_root.root() else {
            return resolved.value.metadata_root.inline_keys();
        };
        let mut keys = Vec::new();
        let mut work = crate::filesystem::tree::attribute::patch::AttributePatchWork::default();
        crate::filesystem::tree::attribute::patch::visit_keys_counted(
            self.reader,
            root,
            &mut work,
            |key, _| {
                if keys.len() == MAXIMUM_ATTRIBUTE_KEYS {
                    return Err(ContentError::ObjectLimitExceeded {
                        limit: MAXIMUM_ATTRIBUTE_KEYS,
                        actual: keys.len() + 1,
                    });
                }
                keys.push(key.clone());
                Ok(())
            },
        )?;
        self.work.attributes.pages_read = self
            .work
            .attributes
            .pages_read
            .saturating_add(work.base_pages);
        self.work.attributes.read_waves = self
            .work
            .attributes
            .read_waves
            .saturating_add(work.base_pages);
        Ok(keys)
    }

    fn table(&self) -> InodeTable {
        InodeTable {
            root: self.root.inode_table(),
            root_serial: self.root.root_inode().serial(),
        }
    }

    /// Reads one inode record the walk demands.
    ///
    /// A serial the table does not hold is a **logical** absence, not provider
    /// absence: the lookup miss is `Ok(None)` from
    /// [`inode_lookup`](crate::filesystem::tree::inode::read::lookup), whose own contract
    /// is that *"an absent serial is reported as absent rather than as a missing
    /// object"*. `MissingObject` is the provider's answer and for nothing else —
    /// `object::access`, `cas::provider` and `error.rs` all say so — and a provider
    /// that does not hold an object this walk names never reaches this line: it
    /// returns `Err(MissingObject)` from the read itself.
    ///
    /// The reference tree answers the analogous site the same way
    /// (`tree/inode/table.rs`). This layer holds no completeness proof for the tree
    /// it walks — a resolve reads one path component at a time and never loads the
    /// whole inode table — so it is not entitled to call a lookup miss a torn tree;
    /// that judgement belongs where inputs are checked, in `validate`.
    fn inode(&mut self, table: InodeTable, serial: u64) -> ContentResult<InodeValue> {
        inode_lookup(self.reader, table, serial, &mut self.work.inode)?
            .ok_or(ContentError::PathNotFound)
    }
}
