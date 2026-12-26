//! External captured resident fixture adapter. No production provider is selected.
use layerfs_content::filesystem::construction::input::RowSource;
use layerfs_content::filesystem::{
    DirectoryChangeLookup, DirectoryChangeSource, DirectoryHeader, DirectoryHeaderSource,
    DirectoryUpdate, FilesystemInput, InodeRowSource, InodeUpdate, PathName, SerialRowSource,
    StreamedFilesystemInput, StreamedRowSource,
};
use layerfs_content::object::inode_leaf::InodeValue;
use layerfs_content::ContentResult;
use std::cell::{Cell, RefCell};
struct Headers<'a>(std::slice::Iter<'a, DirectoryUpdate>);
impl DirectoryHeaderSource for Headers<'_> {
    fn next_row(&mut self) -> ContentResult<Option<DirectoryHeader>> {
        Ok(self.0.next().map(|row| DirectoryHeader {
            parent: row.parent,
            change_rows: row.changes.len() as u64,
        }))
    }
}
struct Changes<'a>(std::slice::Iter<'a, (PathName, Option<u64>)>);
impl DirectoryChangeSource for Changes<'_> {
    fn next_row(&mut self) -> ContentResult<Option<(PathName, Option<u64>)>> {
        Ok(self.0.next().cloned())
    }
}
/// The rows of one input.
pub struct Rows<'a> {
    pub input: &'a FilesystemInput<'a>,
    /// The input whose new serials the source lists: the same one, but for a
    /// test of a source that disagrees with its own points.
    pub listed: &'a FilesystemInput<'a>,
    /// Passes over the values so far, and the pass that misses the last one.
    pub value_passes: Cell<usize>,
    pub short_pass: Option<usize>,
    /// Passes over the changed names of one directory so far.
    pub name_passes: Cell<usize>,
    /// The serials of every question for more than one value.
    pub value_windows: RefCell<Vec<Vec<u64>>>,
}
impl<'a> Rows<'a> {
    pub fn of(input: &'a FilesystemInput<'a>) -> Self {
        Self {
            input,
            listed: input,
            value_passes: Cell::new(0),
            short_pass: None,
            name_passes: Cell::new(0),
            value_windows: RefCell::default(),
        }
    }
}
struct Values<'a>(std::slice::Iter<'a, InodeUpdate>);
impl InodeRowSource for Values<'_> {
    fn next_row(&mut self) -> ContentResult<Option<InodeUpdate>> {
        Ok(self.0.next().copied())
    }
}
impl StreamedRowSource for Rows<'_> {
    fn directory_rows(&self) -> usize {
        self.input.directories.len()
    }
    fn inode_rows(&self) -> usize {
        self.input.inodes.len()
    }
    fn new_rows(&self) -> usize {
        self.listed.new_inodes.len()
    }
    fn directory_headers(&self) -> ContentResult<Box<dyn DirectoryHeaderSource + '_>> {
        Ok(Box::new(Headers(self.input.directories.iter())))
    }
    fn directory_header(&self, parent: u64) -> ContentResult<Option<DirectoryHeader>> {
        Ok(self
            .input
            .directories
            .iter()
            .find(|row| row.parent == parent)
            .map(|row| DirectoryHeader {
                parent,
                change_rows: row.changes.len() as u64,
            }))
    }
    fn directory_changes(&self, parent: u64) -> ContentResult<Box<dyn DirectoryChangeSource + '_>> {
        self.name_passes.set(self.name_passes.get() + 1);
        let row = self
            .input
            .directories
            .iter()
            .find(|row| row.parent == parent)
            .expect("sealed header");
        Ok(Box::new(Changes(row.changes.iter())))
    }
    fn directory_change(
        &self,
        parent: u64,
        name: &PathName,
    ) -> ContentResult<DirectoryChangeLookup> {
        Ok(self
            .input
            .directories
            .iter()
            .find(|row| row.parent == parent)
            .and_then(|row| row.changes.iter().find(|(key, _)| key == name))
            .map_or(DirectoryChangeLookup::Unchanged, |(_, binding)| {
                binding.map_or(DirectoryChangeLookup::Removed, DirectoryChangeLookup::Bound)
            }))
    }
    fn inodes(&self) -> ContentResult<Box<dyn InodeRowSource + '_>> {
        self.value_passes.set(self.value_passes.get() + 1);
        let short = usize::from(self.short_pass == Some(self.value_passes.get()));
        let rows = &self.input.inodes[..self.input.inodes.len() - short];
        Ok(Box::new(Values(rows.iter())))
    }
    fn new_inodes(&self) -> ContentResult<Box<dyn SerialRowSource + '_>> {
        self.listed.new_inodes()
    }
    fn value_for(&self, serial: u64) -> ContentResult<Option<InodeValue>> {
        self.input.value_for(serial)
    }
    fn values_for(&self, serials: &[u64]) -> ContentResult<Vec<Option<InodeValue>>> {
        assert!(serials.len() <= 64, "one question asks at most 64 serials");
        self.value_windows.borrow_mut().push(serials.to_vec());
        serials
            .iter()
            .map(|serial| self.value_for(*serial))
            .collect()
    }
    fn new_position(&self, serial: u64) -> ContentResult<Option<usize>> {
        self.input.new_position(serial)
    }
}
pub fn prepared<'a>(rows: &'a Rows<'a>) -> StreamedFilesystemInput<'a> {
    StreamedFilesystemInput {
        base: rows.input.base,
        scope: rows.input.scope,
        root_serial: rows.input.root_serial,
        resources: rows.input.resources,
        rows,
    }
}
