//! Opt-in kernel writeback cache: its refusal, the drain and the write-out
//! failures a Commit reports.
//!
//! On a writeback mount the kernel holds dirty pages of files open for
//! writing and writes them out later. Before a Commit, a status (through
//! [`layerfs_protocol::daemon::Request::Drain`]) and a normal unmount, the
//! daemon drains: every regular file the mount holds open through a writable
//! handle is opened through the mount by a name the kernel itself gave it
//! (overlay `kernel/names.rs`: recorded at LOOKUP, READDIRPLUS, CREATE,
//! MKNOD and LINK, moved by a rename, removed by an unlink or FORGET), its
//! inode checked and `fsync`ed once. A successful `fsync` means every
//! write-out WRITE of that file was answered and the kernel held no write-out
//! error it had not reported (FSYNC itself is `ENOSYS`). A failed one says
//! neither: Linux answers an unreported write-out error without waiting for
//! the WRITEs still running.
//!
//! So a failed `fsync` fails the drain closed. It is not tried again, by
//! that name or another: the serial is recorded as a write-out failure, the
//! other files are still drained, a status or unmount drain refuses `Failed`
//! and a Commit refuses `Failed` (phase `commit:writeback`) and publishes
//! nothing. A failure recorded after that refusal, by a write-out that was
//! still running, refuses a later Commit, except for a file with no name left
//! that the refusal marked: no Commit can publish it. The mark ends once a
//! drain's `fsync` of the file succeeds, or once a Commit reads the record
//! with no writable handle of the file left, so a later write's failure is
//! reported. One case is not seen: an error the kernel raised itself, with no
//! refused WRITE, that the writer's own `fsync`, `msync` or `close` consumed
//! before any drain.
//!
//! A normal unmount, after its drain and dirty check, refuses `Failed` (phase
//! `unmount:writeback`) while the record holds a failure the next Commit
//! would report: a view with no change left would otherwise end the record
//! unseen. The record stays. A Commit reports it, clears it and publishes
//! nothing, and the unmount can follow; a discard or forced unmount drops it.
//! A failure recorded between that check and the detach ends with the mount,
//! as a change written there does.
//!
//! The walk follows the name's chain from the mount directory one
//! component at a time with `openat`: each directory `O_PATH |
//! O_DIRECTORY | O_NOFOLLOW`, the file `O_RDONLY | O_NOFOLLOW |
//! O_NONBLOCK`, then `fstat` must show a regular file with the expected
//! inode. So no symlink is followed, no FIFO or device is opened for
//! reading, depth is no path-length limit, and a renamed directory is
//! walked at its current name. The file must also be on the mount's own
//! device (the mount directory's `st_dev`), so nothing mounted below the
//! Workspace is opened. A file with several names is tried by each until
//! one passes. A name the kernel does not have yet, because it is still
//! applying the CREATE or RENAME that made it, is waited for ([`settle`]).
//! A file none of its kernel names reaches (none recorded:
//! opened by a name since unlinked, its other names never looked up; or
//! each one gone under it, a directory above it renamed by a merge) is
//! named from the live view instead (`Service::live_paths`), its
//! components kept as raw bytes, and walked the same way. A file with no
//! name left (unlinked) is skipped: it is not committed. One that no name
//! reaches refuses `Busy` naming what is known. The drain runs on the
//! control thread, never on a receive loop, under no Workspace lock and no
//! mutation hold; its files are opened on a thread of its own
//! ([`write_out_each`]), and its descriptors live only for their one `fsync`. Its
//! duration follows the dirty bytes: each `fsync` waits for the kernel to
//! write that file's dirty pages out, so a large unwritten file makes the
//! Commit, status or unmount that drains wait for its write-out.
//!
//! The drain's own `fsync` and close consume the error a refused write-out
//! left on the file (`AS_EIO`): the writer's `close` may then return 0. Its
//! own `fsync` or `msync` still reports it (`errseq`), and the Commit
//! refuses `Failed` (phase `commit:writeback`) naming the file: that refusal
//! is the report that cannot be missed. It comes once for a write-out that
//! had ended by then.
use super::{
    registry::{attachable, bound, bound_mut},
    Failure, Service, Success,
};
use crate::store::BoundWorkspace;
use layerfs_content::{
    compare::{locate, TreeTable},
    filesystem::FilesystemRootId,
    ObjectId,
};
use layerfs_overlay::{KernelNames, CHANGED_ROWS};
use layerfs_protocol::{
    daemon::{ControlCode, Reply, WorkspaceToken},
    sdk::{SdkRefusal, SdkValue},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

/// Paths a write-out refusal names, at most; the count covers the rest.
const WRITEOUT_PATHS: usize = 16;
/// Base directories one walk for a live path may list.
const WALK: usize = 4096;
/// Most changed bindings one live path follows.
const DEPTH: usize = 256;

/// A serving writeback mount: its Workspace and mount directory.
type Serving = (Arc<BoundWorkspace>, PathBuf);

/// What one drain's `fsync`s answered.
pub(crate) struct Fsyncs {
    /// The Workspace is mounted with writeback.
    pub writeback: bool,
    /// The serials whose `fsync` failed, each already in the write-out record.
    pub unflushed: Vec<u64>,
    /// The serials whose `fsync` succeeded.
    flushed: Vec<u64>,
}

impl Service {
    /// A writeback Attach the route or kernel cannot serve: `Unsupported`
    /// (phase `attach:writeback`), with no fallback to the default profile.
    /// Only a binding an Attach could still admit (no kernel connection, no
    /// operation, no custody) is touched: any other is refused as a second
    /// Attach is, with no side effect. The bind before it is released
    /// first: its caller sends no unmount after this refusal, and a fresh
    /// binding's overlay file must not stay behind. A binding no kernel
    /// ever served holds only what its bind wrote (its marker frontier's
    /// whiteouts), no user work, so it is released with discard and
    /// `released: false` means only a close that failed. One served before
    /// is released as a normal unmount without discard would, and kept with
    /// `released: false` when it has changes.
    pub(crate) fn refuse_writeback(
        &self,
        token: WorkspaceToken,
        message: &str,
    ) -> Result<Success, Failure> {
        self.refuse_attach(token, "attach:writeback", message)
    }
    /// Why an `allow_other` Attach (#1207) is refused by a daemon whose
    /// mounts are not the `fuse-user` route: the direct FUSE route, NFS, and
    /// every daemon off Linux.
    pub(crate) const ALLOW_OTHER_OFF_ROUTE: &'static str =
        "allow_other is a host-mount option of the fuse-user route (host mode on Linux); \
         this daemon's mounts take no such choice: mount without --allow-other";
    /// [`Self::refuse_writeback`] for any mount profile an Attach asked for
    /// and this daemon cannot serve, under its own `phase`
    /// (`attach:allow-other`, #1207): the same release of the bind before
    /// it, and the same `Unsupported` answer.
    pub(crate) fn refuse_attach(
        &self,
        token: WorkspaceToken,
        phase: &str,
        message: &str,
    ) -> Result<Success, Failure> {
        let (discard, epoch) = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let binding = bound(&entries, token)?;
            attachable(token, binding)?;
            (!binding.attached, binding.epoch)
        };
        let control = layerfs_protocol::daemon::UnmountControl { token, discard };
        let released = matches!(
            self.unmount_bound(control, Some(epoch)),
            Ok(Success {
                reply: Reply::Unmounted(_),
                ..
            })
        );
        Ok(Success::reply(Reply::SdkRefused(SdkRefusal {
            code: "Unsupported".into(),
            message: message.into(),
            detail: SdkValue::map([
                ("phase", SdkValue::text(phase)),
                ("released", SdkValue::Bool(released)),
            ]),
        })))
    }
    /// Answers [`layerfs_protocol::daemon::Request::Drain`]: a drain of a
    /// writeback Workspace, the client's write-back of one served over NFS
    /// ([`Self::flush_client`]), nothing for any other bound one.
    pub(crate) fn drain_request(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        crate::telemetry::timed("drain", |_| {
            self.drain(token, "drain")?;
            self.flush_client(token, "drain", false)
        })?;
        Ok(Success::reply(Reply::Drained(token)))
    }
    /// The drain before a Commit, then the write-out failures recorded
    /// since the last one, this drain's failed `fsync`s among them: those
    /// refuse it `Failed` (phase `commit:writeback`) naming their paths,
    /// and the record is cleared. Returns whether the Workspace is mounted
    /// with writeback.
    pub(crate) fn drain_for_commit(&self, token: WorkspaceToken) -> Result<bool, Failure> {
        let drained =
            crate::telemetry::timed("drain", |_| self.drain_files(token, "commit:drain"))?;
        if !drained.writeback {
            return Ok(false);
        }
        // Read before the record: a file with no writable handle here had
        // every write-out answered, so whatever failed is in the record now.
        let mut running = self.write_handles(token)?;
        for serial in &drained.flushed {
            running.remove(serial);
        }
        let (workspace, mut failed) = self.take_writeout_failures(token)?;
        if drained.unflushed.is_empty() {
            failed = self.reportable(token, &workspace, failed)?;
            self.settle_marks(token, &running, &[])?;
        } else {
            self.settle_marks(token, &running, &failed)?;
        }
        if failed.is_empty() {
            return Ok(true);
        }
        let listed = self.listed(&workspace, &failed);
        Err(Failure::kernel(
            ControlCode::Failed,
            "commit:writeback",
            format!(
                "the kernel's write-out of {} file(s) was refused since the last Commit: {listed}",
                failed.len(),
            ),
        ))
    }
    /// A normal unmount's check, after its drain and dirty check: a recorded
    /// write-out failure the next Commit would report refuses it `Failed`
    /// (phase `unmount:writeback`). The record is left for that Commit.
    pub(crate) fn refuse_unreported(&self, token: WorkspaceToken) -> Result<(), Failure> {
        let (workspace, failed) = self.recorded_writeout_failures(token)?;
        if failed.is_empty() {
            return Ok(());
        }
        let failed = self.reportable(token, &workspace, failed)?;
        if failed.is_empty() {
            return Ok(());
        }
        let listed = self.listed(&workspace, &failed);
        Err(Failure::kernel(
            ControlCode::Failed,
            "unmount:writeback",
            format!(
                "the kernel's write-out of {} file(s) was refused and no Commit has reported it; \
                 a Commit reports it and clears it, an unmount with discard drops it: {listed}",
                failed.len(),
            ),
        ))
    }
    /// Those of the recorded `failed` a Commit reports: all but a marked file
    /// that no name reaches any more. A view that cannot answer keeps it.
    fn reportable(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        mut failed: Vec<u64>,
    ) -> Result<Vec<u64>, Failure> {
        let early = self.early_named(token, &failed)?;
        if !early.is_empty() {
            if let Ok(removed) = self.removed(workspace, early) {
                failed.retain(|serial| !removed.contains(serial));
            }
        }
        Ok(failed)
    }
    /// The paths of `serials` as a refusal names them.
    fn listed(&self, workspace: &BoundWorkspace, serials: &[u64]) -> String {
        // Best effort: the names are for the reader, the count is the fact.
        let mut known = self
            .job(workspace.route(), |client, route| {
                client.kernel_names(route, serials.to_vec())
            })
            .unwrap_or_default()
            .into_iter()
            .peekable();
        let mut files: Vec<KernelNames> = serials
            .iter()
            .map(|&serial| {
                known
                    .next_if(|names| names.serial == serial)
                    .unwrap_or(KernelNames {
                        serial,
                        paths: Vec::new(),
                    })
            })
            .collect();
        let _ = self.name_unrecorded(workspace, &mut files);
        let named = files
            .iter()
            .filter_map(|file| file.paths.first())
            .map(|path| rendered(path))
            .take(WRITEOUT_PATHS)
            .collect::<Vec<_>>();
        let nameless = files.iter().filter(|file| file.paths.is_empty()).count();
        let mut listed = named.join(", ");
        if nameless > 0 {
            if !listed.is_empty() {
                listed.push_str("; ");
            }
            listed.push_str(&format!("{nameless} file(s) with no name left"));
        }
        listed
    }
    /// Drains a writeback Workspace whose kernel connection is serving;
    /// returns whether it is mounted with writeback. Refusals carry `phase`:
    /// a file the drain could not reach is `Busy`, one whose `fsync` failed
    /// is `Failed`.
    pub(crate) fn drain(
        &self,
        token: WorkspaceToken,
        phase: &'static str,
    ) -> Result<bool, Failure> {
        let drained = self.drain_files(token, phase)?;
        self.refuse_unflushed(token, drained.unflushed, phase)?;
        Ok(drained.writeback)
    }
    /// `Failed` at `phase` for the serials a drain could not `fsync`.
    pub(crate) fn refuse_unflushed(
        &self,
        token: WorkspaceToken,
        unflushed: Vec<u64>,
        phase: &'static str,
    ) -> Result<(), Failure> {
        if unflushed.is_empty() {
            return Ok(());
        }
        let workspace = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            bound(&entries, token)?.workspace.clone()
        };
        let listed = self.listed(&workspace, &unflushed);
        Err(Failure::kernel(
            ControlCode::Failed,
            phase,
            format!(
                "the kernel reported a failed write-out of {} file(s): {listed}",
                unflushed.len(),
            ),
        ))
    }
    /// One `fsync` of each file open for writing, its answer noted in the
    /// write-out record at once.
    pub(crate) fn drain_files(
        &self,
        token: WorkspaceToken,
        phase: &'static str,
    ) -> Result<Fsyncs, Failure> {
        let (writeback, serving) = self.serving_writeback(token)?;
        let mut drained = Fsyncs {
            writeback,
            unflushed: Vec::new(),
            flushed: Vec::new(),
        };
        let Some((workspace, directory)) = serving else {
            return Ok(drained);
        };
        // A Commit's listing also starts the watch its capture checks: a
        // file open for writing renamed from here on may be published
        // without bytes the kernel still holds.
        let commit = phase == "commit:drain";
        let open = self.job(workspace.route(), |client, route| {
            client.writable_kernel_names(route, commit)
        })?;
        let mut unreached = Vec::new();
        write_out_each(&directory, &open, phase, |serial, answer| {
            match answer {
                Ok(answered) => self.note_fsync(token, serial, answered, &mut drained)?,
                Err(reason) => unreached.push((serial, reason)),
            }
            Ok(())
        })?;
        if unreached.is_empty() {
            return Ok(drained);
        }
        // No kernel name reached these: their live-view names, walked the
        // same way.
        let serials: Vec<u64> = unreached.iter().map(|(serial, _)| *serial).collect();
        let mut live = self.live_paths(&workspace, &serials)?;
        let files: Vec<KernelNames> = (serials.iter())
            .map(|&serial| KernelNames {
                serial,
                paths: live.remove(&serial).into_iter().collect(),
            })
            .collect();
        let mut missed = unreached.into_iter().zip(&files);
        write_out_each(&directory, &files, phase, |serial, answer| {
            let first = missed.next();
            match (answer, first) {
                (Ok(answered), _) => self.note_fsync(token, serial, answered, &mut drained),
                (Err(again), Some(((_, reason), file))) => {
                    let detail = match file.paths.is_empty() {
                        true => reason,
                        false => format!("{reason}; by its live name {again}"),
                    };
                    Err(Failure::kernel(ControlCode::Busy, phase, detail))
                }
                (Err(again), None) => Err(Failure::kernel(ControlCode::Busy, phase, again)),
            }
        })?;
        Ok(drained)
    }
    /// A file open for writing with no kernel name left that still has
    /// one (opened by a name since unlinked, its other names never looked
    /// up) is named from the live view instead ([`Self::live_paths`]). The
    /// walk to it is the same `openat` walk, so a stale or hostile path
    /// refuses rather than opens anything else.
    fn name_unrecorded(
        &self,
        workspace: &BoundWorkspace,
        files: &mut [KernelNames],
    ) -> Result<(), Failure> {
        let wanted: Vec<u64> = files
            .iter()
            .filter(|file| file.paths.is_empty())
            .map(|file| file.serial)
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        let mut paths = self.live_paths(workspace, &wanted)?;
        for file in files.iter_mut().filter(|file| file.paths.is_empty()) {
            if let Some(path) = paths.remove(&file.serial) {
                file.paths.push(path);
            }
        }
        Ok(())
    }
    /// For one Commit or resolution of a serving writeback mount: what
    /// drops a kernel entry by its parent serial and name, so a merge's
    /// check can release files the kernel references only through cached
    /// names (store-service `commit/live.rs`). `None` otherwise.
    pub(crate) fn entry_notifier(
        &self,
        token: WorkspaceToken,
        writeback: bool,
    ) -> Option<crate::store::EntryNotifier> {
        if !writeback {
            return None;
        }
        let entries = self.entries.lock().ok()?;
        let binding = bound(&entries, token).ok()?;
        if !binding.writeback {
            return None;
        }
        match &binding.kernel {
            #[cfg(target_os = "linux")]
            super::kernel::Kernel::Ready(attached) => {
                let invalidator = attached.session.invalidator()?;
                Some(Arc::new(move |parent, name: &[u8]| {
                    let _ = invalidator.entry_bytes(parent, name);
                }))
            }
            _ => None,
        }
    }
    /// Whether the bound Workspace is mounted with writeback, and its
    /// Workspace and mount directory while that mount serves.
    fn serving_writeback(&self, token: WorkspaceToken) -> Result<(bool, Option<Serving>), Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound(&entries, token)?;
        if !binding.writeback {
            return Ok((false, None));
        }
        let serving = match &binding.kernel {
            #[cfg(target_os = "linux")]
            super::kernel::Kernel::Ready(attached) => Some((
                binding.workspace.clone(),
                attached.session.directory().to_path_buf(),
            )),
            _ => None,
        };
        Ok((true, serving))
    }
    /// Takes the serials the write-out record holds.
    fn take_writeout_failures(
        &self,
        token: WorkspaceToken,
    ) -> Result<(Arc<BoundWorkspace>, Vec<u64>), Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound_mut(&mut entries, token)?;
        let failed = match &binding.kernel {
            #[cfg(target_os = "linux")]
            super::kernel::Kernel::Ready(attached) => attached.session.take_writeout_failures(),
            _ => Vec::new(),
        };
        Ok((binding.workspace.clone(), failed))
    }
    /// One drain `fsync`'s answer. A failed one is recorded at once, so a
    /// later refusal of the same drain keeps it; a successful one ends the
    /// file's mark.
    fn note_fsync(
        &self,
        token: WorkspaceToken,
        serial: u64,
        answered: bool,
        drained: &mut Fsyncs,
    ) -> Result<(), Failure> {
        if answered {
            drained.flushed.push(serial);
        } else {
            drained.unflushed.push(serial);
        }
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        match &bound(&entries, token)?.kernel {
            #[cfg(target_os = "linux")]
            super::kernel::Kernel::Ready(attached) => {
                if answered {
                    attached.session.writeout_flushed(serial);
                } else {
                    attached.session.record_writeout_failure(serial);
                }
            }
            _ => {}
        }
        Ok(())
    }
    /// The serials the serving writeback mount holds a writable handle of.
    fn write_handles(&self, token: WorkspaceToken) -> Result<BTreeSet<u64>, Failure> {
        let (_, serving) = self.serving_writeback(token)?;
        let Some((workspace, _)) = serving else {
            return Ok(BTreeSet::new());
        };
        let serials = self.job(workspace.route(), |client, route| {
            client.kernel_write_handles(route)
        })?;
        Ok(serials.into_iter().collect())
    }
    /// The serials the write-out record holds, left there.
    fn recorded_writeout_failures(
        &self,
        token: WorkspaceToken,
    ) -> Result<(Arc<BoundWorkspace>, Vec<u64>), Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound(&entries, token)?;
        let failed = match &binding.kernel {
            #[cfg(target_os = "linux")]
            super::kernel::Kernel::Ready(attached) => attached.session.writeout_failures(),
            _ => Vec::new(),
        };
        Ok((binding.workspace.clone(), failed))
    }
    /// After a Commit read the record: marks `named` and keeps only the marks
    /// of `running` (`KernelSession::settle_writeouts`).
    fn settle_marks(
        &self,
        token: WorkspaceToken,
        running: &BTreeSet<u64>,
        named: &[u64],
    ) -> Result<(), Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        match &bound(&entries, token)?.kernel {
            #[cfg(target_os = "linux")]
            super::kernel::Kernel::Ready(attached) => {
                attached.session.settle_writeouts(running, named);
            }
            _ => {
                let _ = (running, named);
            }
        }
        Ok(())
    }
    /// Those of `serials` that are marked.
    fn early_named(&self, token: WorkspaceToken, serials: &[u64]) -> Result<Vec<u64>, Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        Ok(match &bound(&entries, token)?.kernel {
            #[cfg(target_os = "linux")]
            super::kernel::Kernel::Ready(attached) => {
                attached.session.early_named_writeouts(serials)
            }
            _ => {
                let _ = serials;
                Vec::new()
            }
        })
    }
    /// Those of `serials` with no name left: a link count of zero, or no
    /// local row and no inode in the base.
    fn removed(
        &self,
        workspace: &BoundWorkspace,
        serials: Vec<u64>,
    ) -> Result<BTreeSet<u64>, Failure> {
        let route = workspace.route();
        let links = self.job(route, |client, route| {
            client.link_counts(route, serials.clone())
        })?;
        let mut removed = BTreeSet::new();
        let mut unknown = Vec::new();
        for (&serial, links) in serials.iter().zip(links) {
            match links {
                Some(0) => {
                    removed.insert(serial);
                }
                Some(_) => {}
                None => unknown.push(serial),
            }
        }
        if unknown.is_empty() {
            return Ok(removed);
        }
        let binding = workspace.snapshot().map_err(Failure::Workspace)?;
        let state = self.job(route, |client, route| client.state(route))?;
        let reader = self.store.ports(binding.scope);
        let failed = |error: layerfs_content::ContentError| {
            Failure::Workspace(layerfs_vfs::WorkspaceError::Service(Box::new(error)))
        };
        let base = ObjectId::from_bytes(&state.base_root).map_err(failed)?;
        let tree = TreeTable::open(reader.as_ref(), FilesystemRootId(base)).map_err(failed)?;
        let values = tree.values(reader.as_ref(), &unknown).map_err(failed)?;
        removed.extend(
            unknown
                .into_iter()
                .zip(values)
                .filter_map(|(serial, value)| value.is_none().then_some(serial)),
        );
        Ok(removed)
    }
    /// The live paths of `serials` that have one, as raw components from
    /// the mount root: a changed binding first (every window of them is
    /// read), then the local base, walked breadth first up to `WALK`
    /// directories. Only the base serials the wanted paths need
    /// are searched. A limit of this fallback alone: a serial with no binding
    /// of its own takes its base path whole, so a file under a directory this
    /// Workspace renamed gets the directory's old name; its walk then fails
    /// and the drain refuses `Busy` naming it (resolving each base ancestor
    /// through its binding would need the base parent of every serial, which
    /// the tree does not keep).
    fn live_paths(
        &self,
        workspace: &BoundWorkspace,
        serials: &[u64],
    ) -> Result<BTreeMap<u64, Vec<Vec<u8>>>, Failure> {
        let route = workspace.route();
        let binding = workspace.snapshot().map_err(Failure::Workspace)?;
        let state = self.job(route, |client, route| client.state(route))?;
        let mut local = BTreeMap::new();
        let mut after: Option<(u64, Vec<u8>)> = None;
        loop {
            let window = self.job(route, |client, route| {
                client.changed_names(route, after.clone(), CHANGED_ROWS)
            })?;
            let Some((last, _)) = window.last() else {
                break;
            };
            after = Some((last.parent, last.name.clone()));
            for (entry, _) in window {
                if let Some(serial) = entry.serial {
                    local
                        .entry(serial)
                        .or_insert_with(|| (entry.parent, entry.name.clone()));
                }
            }
        }
        // The first serial of each wanted chain that no changed binding names.
        let mut wanted = BTreeSet::new();
        for &serial in serials {
            let mut at = serial;
            for _ in 0..WALK {
                match local.get(&at) {
                    Some((parent, _)) if *parent != at => at = *parent,
                    _ => break,
                }
            }
            wanted.insert(at);
        }
        let reader = self.store.ports(binding.scope);
        let failed = |error: layerfs_content::ContentError| {
            Failure::Workspace(layerfs_vfs::WorkspaceError::Service(Box::new(error)))
        };
        let base = ObjectId::from_bytes(&state.base_root).map_err(failed)?;
        let tree = TreeTable::open(reader.as_ref(), FilesystemRootId(base)).map_err(failed)?;
        let root = tree.root_serial();
        let base = locate(reader.as_ref(), &tree, &wanted, WALK).map_err(failed)?;
        Ok(serials
            .iter()
            .filter_map(|&serial| Some((serial, live_components(&local, &base, root, serial)?)))
            .collect())
    }
}

/// One serial's live path as raw components: its changed bindings up to
/// the first serial they do not name, then that serial's base path (whose
/// names construction proved UTF-8). `None` without one, or deeper than
/// `DEPTH` changed bindings.
fn live_components(
    local: &BTreeMap<u64, (u64, Vec<u8>)>,
    base: &BTreeMap<u64, String>,
    root: u64,
    serial: u64,
) -> Option<Vec<Vec<u8>>> {
    let mut components = Vec::new();
    let mut at = serial;
    for _ in 0..DEPTH {
        if at == root {
            components.reverse();
            return Some(components);
        }
        let Some((parent, name)) = local.get(&at) else {
            let mut path: Vec<Vec<u8>> = base
                .get(&at)?
                .split('/')
                .filter(|component| !component.is_empty())
                .map(|component| component.as_bytes().to_vec())
                .collect();
            path.extend(components.into_iter().rev());
            return Some(path);
        };
        components.push(name.clone());
        at = *parent;
    }
    None
}

/// A name chain as a mount-relative path, for a refusal's text only.
fn rendered(components: &[Vec<u8>]) -> String {
    let mut path = String::new();
    for component in components {
        path.push('/');
        path.push_str(&String::from_utf8_lossy(component));
    }
    path
}

/// Writes `files` out one after the other ([`write_out`]) and gives `note` each
/// serial and answer. The next file is opened only once `note` accepted the
/// answer: an `fsync` consumes the error the kernel keeps on a file, so none may
/// run whose answer would not be recorded. An error from `note` ends the drain
/// there.
///
/// The files are opened by one thread that lives for this call and has a
/// descriptor table of its own. An `fsync` through the daemon's own mount
/// sleeps in the kernel until the daemon answers the write-out, and no signal
/// ends that sleep. Were the daemon killed then, a thread that shared its table
/// would keep `/dev/fuse` open, so the connection, the sleep and the process
/// would never end. This way the process's end closes `/dev/fuse`, the kernel
/// ends the connection, and the `fsync` fails. Where the thread cannot get such
/// a table the old fault remains, which is said once on standard error.
fn write_out_each(
    directory: &std::path::Path,
    files: &[KernelNames],
    phase: &'static str,
    mut note: impl FnMut(u64, Result<bool, String>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    if files.is_empty() {
        return Ok(());
    }
    std::thread::scope(|scope| {
        let (ask, asked) = std::sync::mpsc::channel::<&KernelNames>();
        let (tell, answers) = std::sync::mpsc::channel();
        let writes = move || {
            #[cfg(target_os = "linux")]
            leave_descriptors();
            for file in asked {
                if tell
                    .send(write_out(directory, &file.paths, file.serial))
                    .is_err()
                {
                    return;
                }
            }
        };
        std::thread::Builder::new()
            .name("layerfs-drain".into())
            .spawn_scoped(scope, writes)
            .map_err(|error| {
                Failure::kernel(
                    ControlCode::Failed,
                    phase,
                    format!("cannot start the drain's thread: {error}"),
                )
            })?;
        for file in files {
            // Neither end closes before this loop does, unless the thread
            // panicked: the scope panics then too.
            let Some(answer) = ask.send(file).ok().and_then(|()| answers.recv().ok()) else {
                break;
            };
            note(file.serial, answer)?;
        }
        Ok(())
    })
}
/// Gives the drain's thread its own descriptor table ([`own_descriptors`]), or
/// says once that it could not.
#[cfg(target_os = "linux")]
fn leave_descriptors() {
    use std::io::Write as _;
    static SAID: std::sync::Once = std::sync::Once::new();
    if let Err(error) = own_descriptors() {
        SAID.call_once(|| {
            // A log that cannot be written must not fail the drain.
            let _ = writeln!(
                std::io::stderr().lock(),
                "layerfs-daemon: a drain shares the daemon's descriptors, so a daemon killed \
                 during one may not end: {error}"
            );
        });
    }
}
/// Gives the calling thread a copy of the process's descriptor table and closes
/// everything above standard error in the copy. The process's own table stays as
/// it is, and so do its record locks, which belong to that table. A copy that
/// closes runs its file's `flush`. When the listing fails the thread keeps the
/// copies until it ends.
///
/// Only for a new thread of a process with other threads: it holds no
/// descriptor yet that this would close under it, and there is a table to leave.
#[cfg(target_os = "linux")]
fn own_descriptors() -> std::io::Result<()> {
    use std::os::fd::RawFd;
    nix::sched::unshare(nix::sched::CloneFlags::CLONE_FILES)?;
    let mut copies = Vec::new();
    for entry in std::fs::read_dir("/proc/thread-self/fd")? {
        let name = entry?.file_name();
        copies.extend(name.to_str().and_then(|name| name.parse::<RawFd>().ok()));
    }
    for copy in copies.into_iter().filter(|copy| *copy > 2) {
        // Linux frees the number whatever `close` answers. The listing's own is
        // closed already and answers `EBADF`.
        let _ = nix::unistd::close(copy);
    }
    Ok(())
}

/// One file's write-out: walked to through the mount by one of `paths`
/// (module docs), `fsync`ed once and closed. `Ok(false)` is a failed
/// `fsync`, which no other name tries again; `Err` is a file no name
/// reached, its reason naming the file.
#[cfg(target_os = "linux")]
fn write_out(
    directory: &std::path::Path,
    paths: &[Vec<Vec<u8>>],
    serial: u64,
) -> Result<bool, String> {
    let mut reasons = Vec::new();
    for path in paths {
        match open_named(directory, path, serial) {
            Ok(opened) => return Ok(nix::unistd::fsync(&opened).is_ok()),
            Err(reason) => reasons.push(format!("{}: {reason}", rendered(path))),
        }
    }
    if paths.is_empty() {
        return Err(format!(
            "no kernel name known for a file open for writing (inode {})",
            serial.saturating_add(1)
        ));
    }
    Err(reasons.join("; "))
}
/// Opens the regular file `serial` at `path` below `directory`, one
/// component at a time, following no symlink and opening no FIFO or device
/// for reading. The daemon records a CREATE's or RENAME's new name before it
/// replies, and until the kernel has applied that reply it still has the old
/// answer for the name. After an answer that can be such an old one the path is
/// walked once more, now waiting in each directory for the change the kernel is
/// making there ([`settle`]). Any other failure starts no second walk.
#[cfg(target_os = "linux")]
fn open_named(
    directory: &std::path::Path,
    path: &[Vec<u8>],
    serial: u64,
) -> Result<std::os::fd::OwnedFd, String> {
    match walk_named(directory, path, serial, false) {
        Err(Missed::Name(_)) => walk_named(directory, path, serial, true),
        walked => walked,
    }
    .map_err(|missed| match missed {
        Missed::Name(reason) | Missed::Failed(reason) => reason,
    })
}
/// Why a walk did not reach its file.
#[cfg(target_os = "linux")]
enum Missed {
    /// A name is missing, names something else or may not be opened, which can
    /// be the kernel's old answer for a name that is being made or replaced.
    Name(String),
    /// Anything else.
    Failed(String),
}
#[cfg(target_os = "linux")]
impl Missed {
    fn new(error: nix::errno::Errno, reason: String) -> Self {
        use nix::errno::Errno;
        match error {
            // The last two: what a rename replaces is a symlink, or a file or
            // directory this daemon may not open.
            Errno::ENOENT | Errno::ELOOP | Errno::EACCES => Self::Name(reason),
            _ => Self::Failed(reason),
        }
    }
}
/// Waits for the change the kernel is making in the directory `at`, if any. It
/// holds the directory's lock from before it sends a CREATE or RENAME until it
/// has applied the reply, and listing a directory takes that lock, so one
/// listing call returns after the change. A directory that cannot be listed is
/// not waited for.
#[cfg(target_os = "linux")]
fn settle(at: &std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;
    let _ = std::fs::read_dir(format!("/proc/thread-self/fd/{}", at.as_raw_fd()))
        .map(|mut entries| entries.next());
}
/// One walk of [`open_named`]; `waiting` settles each directory before a name
/// is looked up in it.
#[cfg(target_os = "linux")]
fn walk_named(
    directory: &std::path::Path,
    path: &[Vec<u8>],
    serial: u64,
    waiting: bool,
) -> Result<std::os::fd::OwnedFd, Missed> {
    use nix::{
        fcntl::{open, openat, OFlag},
        sys::stat::{fstat, Mode, SFlag},
    };
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let (leaf, parents) = path
        .split_last()
        .ok_or_else(|| Missed::Failed("an empty name".into()))?;
    let walk = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut at = open(directory, walk, Mode::empty())
        .map_err(|error| Missed::Failed(format!("cannot open the mount directory: {error}")))?;
    let device = fstat(&at)
        .map_err(|error| {
            Missed::Failed(format!(
                "cannot read the mount directory's attributes: {error}"
            ))
        })?
        .st_dev;
    for component in parents {
        if waiting {
            settle(&at);
        }
        at = openat(&at, OsStr::from_bytes(component), walk, Mode::empty()).map_err(|error| {
            let name = String::from_utf8_lossy(component);
            Missed::new(error, format!("cannot walk to {name}: {error}"))
        })?;
    }
    if waiting {
        settle(&at);
    }
    let file = openat(
        &at,
        OsStr::from_bytes(leaf),
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| Missed::new(error, format!("cannot open it to write it out: {error}")))?;
    let stat = fstat(&file)
        .map_err(|error| Missed::Failed(format!("cannot read its attributes: {error}")))?;
    // The kernel inode of a serial other than the root is the serial plus
    // one (`layerfs_vfs::inode_number`, on both kernel routes); a file open
    // for writing is never the root directory. The device is the mount's own.
    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
        || Some(stat.st_ino) != serial.checked_add(1)
        || stat.st_dev != device
    {
        return Err(Missed::Name("the name now names another file".into()));
    }
    Ok(file)
}
#[cfg(not(target_os = "linux"))]
fn write_out(_: &std::path::Path, _: &[Vec<Vec<u8>>], _: u64) -> Result<bool, String> {
    Err("writeback mounts require Linux".into())
}
