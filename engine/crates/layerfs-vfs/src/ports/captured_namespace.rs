//! Replayable namespace pages from an independently retained captured reader.
use crate::{OverlayCapturedRuns, WorkspaceResult};
use layerfs_overlay::{CapturedReader, DirectoryEntry, Inode};

/// Stable local namespace changes, over the same exact root/floor as captured
/// inode points and sparse runs. These are captured changes, not a full merged
/// namespace and not current active rows. The caller retains the reader until
/// every cursor/point consumer and original failure disposition has ended.
///
/// Each page contains at most PAGE_ROWS rows. Inodes are strictly increasing by
/// serial; names by (parent, full binary name), including whiteouts. Resume after
/// the last returned key; an empty page terminates that captured sequence. No
/// query refreshes the capture or releases custody. Replaying a sealed pass is
/// distinct from retrying a failed original operation, which is never allowed.
pub trait OverlayCapturedNamespace: OverlayCapturedRuns {
    #[cfg(all(target_os = "linux", feature = "smb-acl"))]
    /// The NT ACL and DOS value, in that order, from the same retained
    /// generation. The caller must not substitute live metadata.
    fn captured_smb_metadata(
        &self,
        _reader: CapturedReader,
        _serial: u64,
    ) -> WorkspaceResult<[Option<Vec<u8>>; 2]> {
        Err(crate::WorkspaceError::Service(
            "SMB capture unavailable".into(),
        ))
    }
    #[cfg(windows)]
    fn captured_windows_metadata(
        &self,
        reader: CapturedReader,
        serial: u64,
    ) -> WorkspaceResult<(Option<Vec<u8>>, Option<u32>)>;
    fn captured_inode_page(
        &self,
        reader: CapturedReader,
        after: u64,
    ) -> WorkspaceResult<Vec<Inode>>;
    /// The names of every directory, at most `limit` rows in one job, which
    /// is at most PAGE_ROWS.
    fn captured_directory_entry_page(
        &self,
        reader: CapturedReader,
        after: Option<(u64, Vec<u8>)>,
        limit: usize,
    ) -> WorkspaceResult<Vec<DirectoryEntry>>;
    /// At most PAGE_ROWS rows of exactly this parent, strictly after `after`
    /// in binary name order, whiteouts included. Empty ends the sequence.
    fn captured_directory_entries(
        &self,
        reader: CapturedReader,
        parent: u64,
        after: Option<Vec<u8>>,
    ) -> WorkspaceResult<Vec<DirectoryEntry>>;
    /// The exact sealed row for this name, or None when the capture has none.
    fn captured_directory_entry(
        &self,
        reader: CapturedReader,
        parent: u64,
        name: &[u8],
    ) -> WorkspaceResult<Option<DirectoryEntry>>;
    /// The exact captured target of a live symlink in the reader's sealed range.
    fn captured_symlink(&self, reader: CapturedReader, serial: u64) -> WorkspaceResult<Vec<u8>>;
    /// Each serial's whole-content digest of its captured bytes, when the
    /// overlay followed them from creation (#364); at most PAGE_ROWS
    /// serials. A provider that keeps none answers None for each.
    fn captured_digests(
        &self,
        _reader: CapturedReader,
        serials: &[u64],
    ) -> WorkspaceResult<Vec<Option<layerfs_overlay::CapturedDigest>>> {
        Ok(vec![None; serials.len()])
    }
    /// Each serial's recorded predecessor: the file a rename put it in place
    /// of (#352 F-063), offered to its construction as a delta base; at most
    /// PAGE_ROWS serials. A provider that keeps none answers None for each.
    fn captured_predecessors(
        &self,
        _reader: CapturedReader,
        serials: &[u64],
    ) -> WorkspaceResult<Vec<Option<u64>>> {
        Ok(vec![None; serials.len()])
    }
    /// Whether each of at most RECORD_ROWS captured files, in serial order, has
    /// content of its own; false says that every byte is the lower view's. None
    /// when the provider cannot say: `captured_runs` can.
    fn captured_written_files(
        &self,
        _reader: CapturedReader,
        _serials: &[u64],
    ) -> WorkspaceResult<Option<Vec<bool>>> {
        Ok(None)
    }
    /// The complete bytes of captured files, named by serial and size in serial
    /// order: at most PAGE_ROWS files and READ_WINDOW bytes, in one job. None
    /// leaves a file to `captured_runs`, and so does a provider that reads no
    /// files together.
    fn captured_small_files(
        &self,
        _reader: CapturedReader,
        files: &[(u64, u64)],
    ) -> WorkspaceResult<Vec<Option<Vec<u8>>>> {
        Ok(vec![None; files.len()])
    }
}

impl OverlayCapturedNamespace for layerfs_overlay::Overlay {
    #[cfg(all(target_os = "linux", feature = "smb-acl"))]
    fn captured_smb_metadata(
        &self,
        reader: CapturedReader,
        serial: u64,
    ) -> WorkspaceResult<[Option<Vec<u8>>; 2]> {
        Ok([
            self.smb_value(serial, false, Some(reader))?,
            self.smb_value(serial, true, Some(reader))?,
        ])
    }
    #[cfg(windows)]
    fn captured_windows_metadata(
        &self,
        reader: CapturedReader,
        serial: u64,
    ) -> WorkspaceResult<(Option<Vec<u8>>, Option<u32>)> {
        Ok((
            self.windows_acl(serial, Some(reader))?,
            self.windows_flags(serial, Some(reader))?,
        ))
    }
    fn captured_inode_page(
        &self,
        reader: CapturedReader,
        after: u64,
    ) -> WorkspaceResult<Vec<Inode>> {
        self.reader_inodes(reader, after, layerfs_overlay::PAGE_ROWS)
            .map_err(Into::into)
    }

    fn captured_directory_entry_page(
        &self,
        reader: CapturedReader,
        after: Option<(u64, Vec<u8>)>,
        limit: usize,
    ) -> WorkspaceResult<Vec<DirectoryEntry>> {
        self.reader_directory_entries(
            reader,
            after
                .as_ref()
                .map(|(parent, name)| (*parent, name.as_slice())),
            limit,
        )
        .map_err(Into::into)
    }

    fn captured_directory_entries(
        &self,
        reader: CapturedReader,
        parent: u64,
        after: Option<Vec<u8>>,
    ) -> WorkspaceResult<Vec<DirectoryEntry>> {
        self.reader_parent_directory_entries(
            reader,
            parent,
            after.as_deref(),
            layerfs_overlay::PAGE_ROWS,
        )
        .map_err(Into::into)
    }

    fn captured_directory_entry(
        &self,
        reader: CapturedReader,
        parent: u64,
        name: &[u8],
    ) -> WorkspaceResult<Option<DirectoryEntry>> {
        self.reader_directory_entry(reader, parent, name)
            .map_err(Into::into)
    }

    fn captured_symlink(&self, reader: CapturedReader, serial: u64) -> WorkspaceResult<Vec<u8>> {
        self.reader_symlink(reader, serial).map_err(Into::into)
    }

    fn captured_digests(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> WorkspaceResult<Vec<Option<layerfs_overlay::CapturedDigest>>> {
        layerfs_overlay::Overlay::captured_digests(self, reader, serials).map_err(Into::into)
    }
    fn captured_predecessors(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> WorkspaceResult<Vec<Option<u64>>> {
        layerfs_overlay::Overlay::captured_predecessors(self, reader, serials).map_err(Into::into)
    }
    fn captured_written_files(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> WorkspaceResult<Option<Vec<bool>>> {
        layerfs_overlay::Overlay::captured_written_files(self, reader, serials).map_err(Into::into)
    }
    fn captured_small_files(
        &self,
        reader: CapturedReader,
        files: &[(u64, u64)],
    ) -> WorkspaceResult<Vec<Option<Vec<u8>>>> {
        layerfs_overlay::Overlay::captured_small_files(self, reader, files).map_err(Into::into)
    }
}
