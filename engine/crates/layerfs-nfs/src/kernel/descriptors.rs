//! The implicit descriptors the export opens for a stateless client: one
//! file descriptor per file and one directory descriptor per enumeration,
//! both bounded, the least recently used closed first.
use super::file_claim::FileClaim;
use super::state::{Held, Kernel, DIRECTORIES_HELD, FILES_HELD};
use crate::kernel::wait::wait;
use crate::protocol::attributes::Status;
use layerfs_vfs::{ports::mount::ServiceError, KernelReadOperation, ViewStat};
use std::collections::HashSet;

impl Kernel {
    /// The facts this export last published or observed for `serial` through
    /// its implicit descriptor, when it holds one and still binds a name for
    /// it. A COMMIT answers from them instead of reading the inode again.
    ///
    /// A serial this export no longer binds a name for answers `None` and is
    /// read again, which then answers what the read answers. That is the case
    /// this export can see: a name another connection removed while this one
    /// kept its own binding still looks live here, so a COMMIT for it answers
    /// the facts last seen and succeeds. What is stale then is at most
    /// `actimeo` old, the reply's post-operation attributes are optional, and
    /// a client that reads, writes or looks the name up then gets the removal.
    pub(crate) fn held_stat(&self, serial: u64) -> Option<ViewStat> {
        let mut table = self.table();
        let tick = table.tick();
        let live = table.names.contains_key(&serial) || table.pinned(serial);
        if !live {
            return None;
        }
        let held = table.files.get_mut(&serial)?;
        held.tick = tick;
        Some(held.stat.clone())
    }
    /// A claim on the implicit descriptor of this serial, opening a suitable
    /// descriptor when the cache does not already offer it.
    pub(crate) fn open_file(&self, serial: u64, writable: bool) -> Result<FileClaim<'_>, Status> {
        {
            let mut table = self.table();
            let tick = table.tick();
            if let Some(held) = table.files.get_mut(&serial) {
                if held.writable || !writable {
                    held.tick = tick;
                    return Ok(FileClaim::acquire(self, serial, held));
                }
            }
        }
        let operation = KernelReadOperation::Open { serial, writable };
        let answer = self
            .observe(serial, None, operation)
            .map_err(|refused| refused.status)?;
        let handle = answer.file.ok_or(Status::ServerFault)?;
        self.cache_file(serial, handle, &answer.stat, writable, true)
            .ok_or(Status::ServerFault)
    }
    /// A CREATE gives its descriptor to the cache without borrowing it.
    pub(crate) fn file_taken(&self, serial: u64, handle: u64, stat: &ViewStat, writable: bool) {
        self.cache_file(serial, handle, stat, writable, false);
    }
    fn cache_file(
        &self,
        serial: u64,
        handle: u64,
        stat: &ViewStat,
        writable: bool,
        borrow: bool,
    ) -> Option<FileClaim<'_>> {
        let limit = FILES_HELD.min((self.lookups_held / 2).max(1));
        let (evicted, closed, claim) = {
            let mut table = self.table();
            let tick = table.tick();
            let current = table.files.get(&serial);
            if let Some(theirs) = current.filter(|held| held.writable || !writable) {
                // Another connection installed a suitable open. Even this
                // losing descriptor is visible to a concurrent Commit drain.
                let claim = borrow.then(|| FileClaim::acquire(self, serial, theirs));
                table.retiring_files.insert(handle, serial);
                (None, Some((serial, handle)), claim)
            } else {
                let evicted = if current.is_none() && table.files.len() >= limit {
                    let pinned: HashSet<u64> = table.pinned_files().collect();
                    oldest(
                        table
                            .files
                            .iter()
                            .filter(|(serial, _)| !pinned.contains(serial))
                            .map(|(serial, held)| (*serial, held.tick)),
                    )
                    .and_then(|victim| {
                        let file = table.files.remove(&victim)?;
                        table.retire_file(victim, file)
                    })
                } else {
                    None
                };
                let held = Held {
                    handle,
                    stat: stat.clone(),
                    tick,
                    writable,
                    users: Default::default(),
                };
                let claim = borrow.then(|| FileClaim::acquire(self, serial, &held));
                let closed = table
                    .files
                    .insert(serial, held)
                    .and_then(|old| table.retire_file(serial, old));
                (evicted, closed, claim)
            }
        };
        for (serial, handle) in evicted.into_iter().chain(closed) {
            self.close_retired_file(serial, handle);
        }
        claim
    }
    pub(crate) fn close_file(&self, serial: u64, handle: u64) -> Result<(), ServiceError> {
        let services = self.services.request(&self.fence)?;
        wait(services.close_file(self.mount, serial, handle)).map(drop)
    }
    /// A fresh implicit directory descriptor for an enumeration from cookie 0.
    pub fn open_directory(&self, serial: u64) -> Result<u64, Status> {
        if crate::apple_double::companions::companion(serial) {
            return Err(Status::NotDir);
        }
        let answer = self
            .observe(serial, None, KernelReadOperation::Opendir { serial })
            .map_err(|refused| refused.status)?;
        let handle = answer.directory.ok_or(Status::ServerFault)?;
        // The visit read the directory's own row: remember it, so a LOOKUP in
        // this directory answers its `dir_attributes` from memory.
        self.observed(&answer.stat);
        let evicted = {
            let mut table = self.table();
            let tick = table.tick();
            let evicted = if table.directories.len() >= DIRECTORIES_HELD {
                oldest(
                    table
                        .directories
                        .iter()
                        .map(|(handle, entry)| (*handle, entry.1)),
                )
                .and_then(|handle| {
                    table
                        .directories
                        .remove(&handle)
                        .map(|entry| (entry.0, handle))
                })
            } else {
                None
            };
            table.directories.insert(handle, (serial, tick));
            evicted
        };
        if let Some((old, descriptor)) = evicted {
            self.close_directory(old, descriptor);
        }
        Ok(handle)
    }
    /// The descriptor of a continuing enumeration, if it is still open.
    pub fn directory(&self, serial: u64, handle: u64) -> Option<u64> {
        let mut table = self.table();
        let tick = table.tick();
        let entry = table.directories.get_mut(&handle)?;
        if entry.0 != serial {
            return None;
        }
        entry.1 = tick;
        Some(handle)
    }
    pub(super) fn close_directory(&self, serial: u64, handle: u64) {
        if let Ok((services, _)) = self.request() {
            drop(wait(services.close_directory(self.mount, serial, handle)));
        }
    }
    /// Retires the implicit descriptors no silly name needs. A Commit waits
    /// for this fixed batch and already retiring descriptors, never for a
    /// later open or for the Store and network work of a READ.
    pub fn close_files(&self) -> Result<usize, super::FileCloseFailure> {
        let (selected, closing, pending) = {
            let mut table = self.table();
            let pinned: HashSet<u64> = table.pinned_files().collect();
            let selected: Vec<u64> = table
                .files
                .keys()
                .filter(|serial| !pinned.contains(serial))
                .copied()
                .collect();
            let mut pending: Vec<u64> = table.retiring_files.keys().copied().collect();
            let closing: Vec<_> = selected
                .iter()
                .filter_map(|serial| {
                    let file = table.files.remove(serial)?;
                    let handle = file.handle;
                    let ready = table.retire_file(*serial, file);
                    if ready.is_none() {
                        pending.push(handle);
                    }
                    ready
                })
                .collect();
            (selected.len(), closing, pending)
        };
        for (serial, handle) in closing {
            self.close_retired_file(serial, handle);
        }
        let mut table = self.table();
        if !pending.is_empty() {
            let mut pending = pending;
            table = self
                .files_drained
                .wait_while(table, |table| {
                    pending.retain(|id| table.retiring_files.contains_key(id));
                    !pending.is_empty()
                })
                .unwrap_or_else(|poison| poison.into_inner());
        }
        match &table.file_close_failure {
            Some(failure) => Err(failure.clone()),
            None => Ok(selected),
        }
    }
    /// Closes every enumeration descriptor; a continuing READDIR then
    /// answers `NFS3ERR_BAD_COOKIE` and the client lists again from the
    /// start. Used after a Commit installed another root. Returns how many.
    pub fn close_directories(&self) -> usize {
        let closing: Vec<(u64, u64)> = std::mem::take(&mut self.table().directories)
            .into_iter()
            .map(|(handle, (serial, _))| (serial, handle))
            .collect();
        for (serial, handle) in &closing {
            self.close_directory(*serial, *handle);
        }
        closing.len()
    }
}
fn oldest(entries: impl Iterator<Item = (u64, u64)>) -> Option<u64> {
    entries.min_by_key(|(_, tick)| *tick).map(|(key, _)| key)
}
