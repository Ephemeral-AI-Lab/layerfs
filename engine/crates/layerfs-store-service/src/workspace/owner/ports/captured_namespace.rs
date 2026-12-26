//! Captured namespace construction over existing bounded original reader jobs.
use crate::OwnerClient;
use layerfs_overlay::{CapturedReader, DirectoryEntry, Inode, PAGE_ROWS};
use layerfs_vfs::{OverlayCapturedNamespace, WorkspaceError, WorkspaceResult};

/// The rows of a page that one job reads. A job holds the Workspace lock, and
/// a page of `PAGE_ROWS` rows would hold it for about a millisecond.
const JOB_ROWS: usize = 256;

/// One page of at most `limit` sealed rows, read in jobs of `JOB_ROWS`: whoever
/// waits for the Workspace comes in between them, and changes none of them.
/// `read` is given the last row so far and the number of rows to read.
fn in_jobs<T>(
    limit: usize,
    mut read: impl FnMut(Option<&T>, usize) -> WorkspaceResult<Vec<T>>,
) -> WorkspaceResult<Vec<T>> {
    let mut page = Vec::new();
    loop {
        let rows = (limit - page.len()).min(JOB_ROWS);
        let next = read(page.last(), rows)?;
        let ended = next.len() < rows;
        page.extend(next);
        if ended || page.len() >= limit {
            return Ok(page);
        }
    }
}

impl OwnerClient {
    /// This synchronous port serves the constructor thread, never a kernel
    /// receive worker. Each call is one attempt under the Workspace lock.
    /// Failure keeps the original input or attempted cause/backing.
    fn captured_namespace_job<T>(
        &self,
        command: impl FnOnce(&crate::OwnerClient, layerfs_vfs::Route) -> Result<T, crate::OwnerError>
            + Send,
    ) -> WorkspaceResult<T> {
        command(
            self,
            self.bound_route()
                .map_err(|cause| WorkspaceError::Service(Box::new(cause)))?,
        )
        .map_err(|cause| WorkspaceError::Service(Box::new(cause)))
    }
}

impl OverlayCapturedNamespace for OwnerClient {
    #[cfg(all(target_os = "linux", feature = "smb-acl"))]
    fn captured_smb_metadata(
        &self,
        reader: CapturedReader,
        serial: u64,
    ) -> WorkspaceResult<[Option<Vec<u8>>; 2]> {
        self.captured_namespace_job(|client, route| {
            client.call(route, crate::ServiceClass::General, None, move |db| {
                Ok([
                    db.smb_value(serial, false, Some(reader))?,
                    db.smb_value(serial, true, Some(reader))?,
                ])
            })
        })
    }
    #[cfg(windows)]
    fn captured_windows_metadata(
        &self,
        reader: CapturedReader,
        serial: u64,
    ) -> WorkspaceResult<(Option<Vec<u8>>, Option<u32>)> {
        self.captured_namespace_job(|client, route| {
            client.call(route, crate::ServiceClass::General, None, move |db| {
                Ok((
                    db.windows_acl(serial, Some(reader))?,
                    db.windows_flags(serial, Some(reader))?,
                ))
            })
        })
    }
    fn captured_inode_page(
        &self,
        reader: CapturedReader,
        after: u64,
    ) -> WorkspaceResult<Vec<Inode>> {
        in_jobs(PAGE_ROWS, |last: Option<&Inode>, rows| {
            let after = last.map_or(after, |last| last.serial);
            self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
                job_client.reader_inodes(route, reader, after, rows)
            })
        })
    }

    fn captured_directory_entry_page(
        &self,
        reader: CapturedReader,
        after: Option<(u64, Vec<u8>)>,
        limit: usize,
    ) -> WorkspaceResult<Vec<DirectoryEntry>> {
        in_jobs(limit, |last: Option<&DirectoryEntry>, rows| {
            let last = last.map(|last| (last.parent, last.name.clone()));
            let after = last.or_else(|| after.clone());
            self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
                job_client.reader_directory_entries(route, reader, after, rows)
            })
        })
    }

    fn captured_directory_entries(
        &self,
        reader: CapturedReader,
        parent: u64,
        after: Option<Vec<u8>>,
    ) -> WorkspaceResult<Vec<DirectoryEntry>> {
        in_jobs(PAGE_ROWS, |last: Option<&DirectoryEntry>, rows| {
            let last = last.map(|last| last.name.clone());
            let after = last.or_else(|| after.clone());
            self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
                job_client.reader_parent_directory_entries(route, reader, parent, after, rows)
            })
        })
    }

    fn captured_directory_entry(
        &self,
        reader: CapturedReader,
        parent: u64,
        name: &[u8],
    ) -> WorkspaceResult<Option<DirectoryEntry>> {
        // The command owns its name, so an unattempted job returns it intact.
        let done = self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
            job_client.reader_directory_entry(route, reader, parent, name.to_vec())
        })?;
        Ok(done)
    }

    fn captured_symlink(&self, reader: CapturedReader, serial: u64) -> WorkspaceResult<Vec<u8>> {
        let done = self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
            job_client.reader_symlink(route, reader, serial)
        })?;
        Ok(done)
    }

    fn captured_digests(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> WorkspaceResult<Vec<Option<layerfs_overlay::CapturedDigest>>> {
        let serials = serials.to_vec();
        self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
            job_client.call(route, crate::ServiceClass::General, None, move |db| {
                db.captured_digests(reader, &serials)
            })
        })
    }

    fn captured_predecessors(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> WorkspaceResult<Vec<Option<u64>>> {
        let serials = serials.to_vec();
        self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
            job_client.call(route, crate::ServiceClass::General, None, move |db| {
                db.captured_predecessors(reader, &serials)
            })
        })
    }

    fn captured_written_files(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> WorkspaceResult<Option<Vec<bool>>> {
        let serials = serials.to_vec();
        self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
            job_client.call(route, crate::ServiceClass::General, None, move |db| {
                db.captured_written_files(reader, &serials)
            })
        })
    }

    fn captured_small_files(
        &self,
        reader: CapturedReader,
        files: &[(u64, u64)],
    ) -> WorkspaceResult<Vec<Option<Vec<u8>>>> {
        let files = files.to_vec();
        self.captured_namespace_job(|job_client: &crate::OwnerClient, route| {
            job_client.call(route, crate::ServiceClass::General, None, move |db| {
                db.captured_small_files(reader, &files)
            })
        })
    }
}
