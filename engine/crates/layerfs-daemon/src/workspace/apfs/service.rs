//! `Service` attach, sync, commit-promotion, unmount and forced teardown for
//! macOS APFSX ASIF Workspaces.
use super::{
    image::{ApfsCache, DetachOutcome},
    manifest::Manifest,
    materialize::join_rel,
    serving::ApfsExport,
};
use crate::store::BoundWorkspace;
use crate::workspace::{
    kernel::{Kernel, MountPoint},
    nfs::{
        custody::{ExportBackend, ExportGuard, ExportKept, Exported},
        export::{kernel_failure, receipt, ExportServing, Stop},
    },
    registry::{bound, bound_mut, Entry},
    Failure, Service, Success,
};
use layerfs_content::ObjectId;
use layerfs_overlay::CleanupState;
use layerfs_protocol::daemon::{
    Activity, ControlCode, DetachDisposition, ForceUnmounted, ForcedCleanup, ForcedFacts,
    ForcedOutcome, MountPhase, MountWork, Reply, TeardownStage, WorkspaceToken,
    MOUNT_DIRECTORY_LIMIT,
};
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Arc,
};

impl Service {
    /// Attaches a macOS Workspace as a CoW-cloned Case-Sensitive APFS (ASIF)
    /// volume directly at the selected mount point (default or `--path`).
    pub(in crate::workspace) fn attach_apfs(
        &self,
        serving: &ExportServing,
        cache: &Arc<ApfsCache>,
        (token, name, target): (WorkspaceToken, Option<&str>, Option<&str>),
        workspace: &Arc<BoundWorkspace>,
    ) -> Result<Exported, Stop> {
        let config = serving.config();
        let point = MountPoint::select(&config.mounts, &self.targets, (token, name, target))
            .map_err(Stop::Unattached)?;
        let (directory, adopted) = (point.path, point.adopted);
        self.hold_target(token, point.reserved)
            .map_err(Stop::Unattached)?;
        let remove = |dir: &Path| {
            if !adopted {
                drop(fs::remove_dir(dir));
            }
        };
        let Some(text) = directory
            .to_str()
            .filter(|text| text.len() <= MOUNT_DIRECTORY_LIMIT)
            .map(str::to_owned)
        else {
            return Err(Stop::Unattached(kernel_failure(
                ControlCode::Invalid,
                "attach:directory",
                "mount directory exceeds the control record bound",
            )));
        };
        let unknown = |failure: Failure| {
            if failure.uncertain() {
                Stop::Unknown(failure)
            } else {
                Stop::Unattached(failure)
            }
        };

        let operation = workspace
            .operation()
            .map_err(|error| Stop::Unattached(Failure::Workspace(error)))?;
        let base = operation
            .workspace()
            .base()
            .map_err(|error| Stop::Unattached(Failure::Workspace(error)))?;
        let root_serial = base.root().root_inode().serial();
        let root_id = base.identity().0;
        if let Err(error) = operation.workspace().prepare_serials(operation.ports()) {
            let failure = match operation.ports().failure() {
                Ok(Some(cause)) => match cause.as_ref() {
                    crate::store::PortError::History(error) => Failure::History(error.clone()),
                    _ => Failure::Workspace(error),
                },
                Ok(None) | Err(_) => Failure::Workspace(error),
            };
            return Err(unknown(failure));
        }
        let (base_asif, mut manifest) = cache.prepare_base(root_id, &base).map_err(|detail| {
            Stop::Unattached(kernel_failure(ControlCode::Failed, "attach:apfs", detail))
        })?;
        drop(operation);

        if let Err(error) = (!adopted).then(|| fs::create_dir(&directory)).transpose() {
            return Err(Stop::Unattached(kernel_failure(
                ControlCode::Failed,
                "attach:directory",
                format!("mount directory {text}: {error}"),
            )));
        }
        let mount = match self.job(workspace.route(), |client: &crate::OwnerClient, route| {
            client.kernel_mount(route, root_serial)
        }) {
            Ok(mount) => mount,
            Err(failure) => {
                remove(&directory);
                return Err(unknown(failure));
            }
        };

        let ws_asif = cache.workspace_image_path(token.namespace);
        let has_user_fseventsd = manifest.entries.contains_key(b".fseventsd".as_slice());
        let dev_node =
            match cache.attach_workspace(&base_asif, &ws_asif, &directory, has_user_fseventsd) {
                Ok(dev) => dev,
                Err(detail) => {
                    remove(&directory);
                    return Err(self.unwind_export(
                        workspace,
                        mount,
                        None,
                        kernel_failure(ControlCode::Failed, "attach:mount", detail),
                    ));
                }
            };

        if let Err(detail) = self.apply_bind_whiteouts(workspace, &directory, &mut manifest) {
            let _ = cache.detach_image(&directory, &dev_node, true);
            let _ = fs::remove_file(&ws_asif);
            remove(&directory);
            return Err(self.unwind_export(
                workspace,
                mount,
                None,
                kernel_failure(ControlCode::Failed, "attach:apfs", detail),
            ));
        }

        let apfs = Arc::new(ApfsExport::new(
            dev_node,
            directory,
            ws_asif,
            cache.clone(),
            root_id,
            manifest,
        ));
        Ok(Exported {
            backend: ExportBackend::Apfs(apfs),
            mount,
            ready: receipt(token, text.clone(), mount, 0),
            tracked: serving.is_mounted(&text).unwrap_or(false),
            adopted,
        })
    }

    /// Removes from the freshly mounted APFSX volume any base paths hidden by
    /// `remove_file` marker whiteouts that `bind` wrote into the overlay.
    fn apply_bind_whiteouts(
        &self,
        workspace: &BoundWorkspace,
        mount_point: &Path,
        manifest: &mut Manifest,
    ) -> Result<(), String> {
        let route = workspace.route();
        let state = self
            .job(route, |client, route| client.observe_state(route))
            .map_err(|e| format!("apfs bind state: {e:?}"))?;
        if state.dirty_directory_entries == 0 {
            return Ok(());
        }
        let mut dir_paths: HashMap<u64, Vec<u8>> = HashMap::new();
        dir_paths.insert(manifest.root_serial, Vec::new());
        for (rel, entry) in &manifest.entries {
            if entry.kind == super::manifest::EntryKind::Dir {
                dir_paths.insert(entry.serial, rel.clone());
            }
        }
        let mut hidden: Vec<Vec<u8>> = Vec::new();
        let mut after: Option<(u64, Vec<u8>)> = None;
        loop {
            let window = self
                .job(route, |client, route| {
                    client.active_directory_entries(route, after.clone())
                })
                .map_err(|e| format!("apfs bind whiteouts: {e:?}"))?;
            let Some(last) = window.last() else { break };
            after = Some((last.parent, last.name.clone()));
            for entry in window {
                if entry.serial.is_none() {
                    if let Some(parent_rel) = dir_paths.get(&entry.parent) {
                        hidden.push(join_rel(parent_rel, &entry.name));
                    }
                }
            }
        }
        for rel in hidden {
            let full = join_rel_path(mount_point, &rel);
            if let Ok(meta) = fs::symlink_metadata(&full) {
                if meta.is_dir() {
                    fs::remove_dir_all(&full)
                        .map_err(|e| format!("whiteout remove_dir_all {}: {e}", full.display()))?;
                } else {
                    fs::remove_file(&full)
                        .map_err(|e| format!("whiteout remove_file {}: {e}", full.display()))?;
                }
            }
            manifest.entries.retain(|k, _| {
                k != &rel
                    && !(k.len() > rel.len()
                        && k.starts_with(&rel)
                        && k.as_bytes_at(rel.len()) == Some(b'/'))
            });
        }
        Ok(())
    }

    /// Synchronizes an APFSX-mounted Workspace into its overlay; no-op for NFS
    /// or unattached Workspaces.
    pub(crate) fn sync_apfs(&self, token: WorkspaceToken) -> Result<(), Failure> {
        let found = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = bound(&entries, token)?;
            match &value.kernel {
                Kernel::Exported(exported) => match &exported.backend {
                    ExportBackend::Apfs(apfs) => Some((apfs.clone(), value.workspace.clone())),
                    ExportBackend::Nfs(_) => None,
                },
                _ => None,
            }
        };
        if let Some((apfs, workspace)) = found {
            apfs.sync_to_overlay(&workspace)
                .map_err(|detail| kernel_failure(ControlCode::Failed, "apfs:sync", detail))?;
        }
        Ok(())
    }

    /// Synchronizes the APFSX Workspace mounted at `directory`, if any.
    pub(crate) fn sync_apfs_by_directory(&self, directory: &str) -> Result<(), Failure> {
        let found = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            entries.values().find_map(|entry| match entry {
                Entry::Bound(value) => match &value.kernel {
                    Kernel::Exported(exported) if exported.ready.directory == directory => {
                        match &exported.backend {
                            ExportBackend::Apfs(apfs) => {
                                Some((apfs.clone(), value.workspace.clone()))
                            }
                            ExportBackend::Nfs(_) => None,
                        }
                    }
                    _ => None,
                },
                Entry::Binding => None,
            })
        };
        if let Some((apfs, workspace)) = found {
            apfs.sync_to_overlay(&workspace)
                .map_err(|detail| kernel_failure(ControlCode::Failed, "apfs:sync", detail))?;
        }
        Ok(())
    }

    /// Records a clean fast-forward Commit on an APFSX Workspace so an
    /// unmodified detach promotes its image into the base cache.
    pub(crate) fn note_apfs_committed(&self, token: WorkspaceToken, new_root: ObjectId) {
        if let Ok(entries) = self.entries.lock() {
            if let Ok(value) = bound(&entries, token) {
                if let Kernel::Exported(exported) = &value.kernel {
                    if let ExportBackend::Apfs(apfs) = &exported.backend {
                        apfs.note_committed(new_root);
                    }
                }
            }
        }
    }

    pub(crate) fn unmount_apfs(
        &self,
        token: WorkspaceToken,
        workspace: Arc<BoundWorkspace>,
        mut export_guard: ExportGuard<'_>,
        prior: Activity,
    ) -> Result<Success, Failure> {
        let apfs = match &export_guard.exported().backend {
            ExportBackend::Apfs(apfs) => apfs.clone(),
            ExportBackend::Nfs(_) => unreachable!("unmount_apfs called on nfs"),
        };
        let promote = apfs.prepare_promote_before_detach();
        match apfs.detach(false) {
            DetachOutcome::Detached => {}
            DetachOutcome::Busy(detail) => {
                let exported = export_guard.disarm();
                self.settle(token, Kernel::Exported(Box::new(exported)), prior);
                return Err(kernel_failure(
                    ControlCode::Busy,
                    "unmount:kernel",
                    format!("client reported the mount busy; no terminal effect: {detail}"),
                ));
            }
            DetachOutcome::Failed(detail) => {
                let gone = export_guard.exported().tracked
                    && self.export.as_ref().is_some_and(|s| {
                        matches!(
                            s.is_mounted(&export_guard.exported().ready.directory),
                            Ok(false)
                        )
                    });
                if !gone {
                    let exported = export_guard.disarm();
                    return Err(self.keep_export(
                        token,
                        TeardownStage::Detach,
                        format!("client unmount: {detail}"),
                        exported,
                        None,
                    ));
                }
            }
        }
        let exported = export_guard.disarm();
        self.teardown_apfs(token, &workspace, exported, promote, None)?;
        self.close(token, &workspace, None, None, true)
    }

    pub(crate) fn force_apfs(
        &self,
        token: WorkspaceToken,
        workspace: Arc<BoundWorkspace>,
        mut export_guard: ExportGuard<'_>,
        mut facts: ForcedFacts,
    ) -> Result<Success, Failure> {
        let apfs = match &export_guard.exported().backend {
            ExportBackend::Apfs(apfs) => apfs.clone(),
            ExportBackend::Nfs(_) => unreachable!("force_apfs called on nfs"),
        };
        match apfs.detach(true) {
            DetachOutcome::Detached => {}
            other => {
                let gone = export_guard.exported().tracked
                    && self.export.as_ref().is_some_and(|s| {
                        matches!(
                            s.is_mounted(&export_guard.exported().ready.directory),
                            Ok(false)
                        )
                    });
                if !gone {
                    let (detach, detail) = match other {
                        DetachOutcome::Busy(detail) => (DetachDisposition::Busy, detail),
                        DetachOutcome::Failed(detail) => (DetachDisposition::Failed, detail),
                        DetachOutcome::Detached => unreachable!(),
                    };
                    facts.detach = detach;
                    let exported = export_guard.disarm();
                    return Err(self.keep_export(
                        token,
                        TeardownStage::Detach,
                        format!("forced client unmount: {detail}"),
                        exported,
                        Some(facts),
                    ));
                }
            }
        }
        facts.detach = DetachDisposition::Detached;
        let exported = export_guard.disarm();
        let work = self.teardown_apfs(token, &workspace, exported, None, Some(facts.clone()))?;
        let kernel = self.closed(token, &workspace, None, Some(facts.clone()), true)?;
        let (cleanup, observation_failure) = match self
            .owner
            .observe_cleanup(None, token.namespace, token.workspace.to_bytes())
            .map_err(Failure::Owner)
        {
            Ok(CleanupState::Held) => (ForcedCleanup::Held, None),
            Ok(CleanupState::Queued) => (ForcedCleanup::Queued, None),
            Ok(CleanupState::Gone) => (ForcedCleanup::Gone, None),
            Ok(CleanupState::Live) => (
                ForcedCleanup::Unobserved,
                Some(Box::new(Failure::Rejected(
                    ControlCode::Unknown,
                    "closed Workspace remains live",
                ))),
            ),
            Err(error) => (ForcedCleanup::Unobserved, Some(Box::new(error))),
        };
        self.depart(
            token,
            Success {
                reply: Reply::ForceUnmounted(Box::new(ForceUnmounted {
                    token,
                    outcome: ForcedOutcome {
                        facts,
                        work,
                        cleanup,
                    },
                })),
                commit: None,
                observation_failure,
                kernel,
            },
            true,
        )
    }

    fn teardown_apfs(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        exported: Exported,
        promote: Option<(ObjectId, Manifest)>,
        forced: Option<ForcedFacts>,
    ) -> Result<MountWork, Failure> {
        let Exported {
            backend,
            mount,
            ready,
            adopted,
            ..
        } = exported;
        let apfs = match backend {
            ExportBackend::Apfs(apfs) => apfs,
            ExportBackend::Nfs(_) => unreachable!("teardown_apfs called on nfs"),
        };
        let work = apfs.work();
        self.export_phase(token, MountPhase::Draining, Some(work));
        apfs.finish_after_detach(promote, adopted);
        if let Err(failure) = self.job(workspace.route(), |client: &crate::OwnerClient, route| {
            client.kernel_revoke(route, mount)
        }) {
            return Err(self.settle_kept(
                token,
                ExportKept {
                    ready: Some(ready),
                    stage: TeardownStage::Revoke,
                    detail: failure.wire().detail,
                    work: None,
                    exported: None,
                    evidence: Box::new((failure, mount)),
                    forced,
                },
            ));
        }
        if let Ok(mut entries) = self.entries.lock() {
            if let Ok(binding) = bound_mut(&mut entries, token) {
                binding.kernel = Kernel::Unattached;
                binding.target = None;
            }
        }
        Ok(work)
    }
}

trait ByteAt {
    fn as_bytes_at(&self, index: usize) -> Option<u8>;
}

impl ByteAt for Vec<u8> {
    fn as_bytes_at(&self, index: usize) -> Option<u8> {
        self.get(index).copied()
    }
}

fn join_rel_path(root: &Path, rel: &[u8]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split(|b| *b == b'/') {
        p.push(OsStr::from_bytes(part));
    }
    p
}
