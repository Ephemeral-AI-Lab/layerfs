//! `Service` attach, direct commit, inspection, unmount and forced teardown
//! for macOS APFSX sparse-raw Workspaces.
use super::{
    image::{strip_macos_fseventsd, ApfsCache, DetachOutcome},
    lazy_http::LazyHttpServer,
    manifest::Manifest,
    materialize::{join_rel, materialize_root},
    serving::ApfsExport,
    synth::{synthesize_root, SynthOutcome, LOCAL_SYNTH_MAX_BYTES},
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

pub(crate) type ApfsTarget = (Arc<ApfsExport>, Arc<BoundWorkspace>);

impl Service {
    /// Attaches a macOS Workspace as a CoW-cloned Case-Sensitive APFS (`APFSX`)
    /// sparse raw volume directly at the selected mount point (default or `--path`).
    ///
    /// - Cache hit: overlaps `clonefile + hdiutil attach` with Manifest load,
    ///   serial preparation and `kernel_mount`, then mounts via `mount_apfs`.
    /// - Cache miss (cold first mount): attaches `template.raw` ONCE and
    ///   materializes directly into `mount_point` (hot UBC, zero double-attach),
    ///   promoting the image into `apfs-cache` upon clean unmount.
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

        let cached = cache.cached_base_paths(root_id);
        let (ws_img, src_for_attach, lazy_server, prebuilt_manifest, is_warm) =
            if let Some((base_img, man_path)) = cached {
                let ext = if base_img.extension().and_then(|e| e.to_str()) == Some("asif") {
                    "asif"
                } else {
                    "raw"
                };
                let ws_img = cache.workspace_image_path(token.namespace, ext);
                (ws_img, Some((base_img, Some(man_path))), None, None, true)
            } else {
                // Cold cache miss: distinguish empty root (fast ASIF template),
                // synthetic local `.raw` (<= 64 MiB), synthetic lazy HTTP+Shadow
                // (> 64 MiB, zero eager file materialization), and fallback.
                let is_empty_root = base
                    .list_after_bytes(root_serial, None, 1, 4096)
                    .map(|p| p.entries.is_empty())
                    .unwrap_or(false);
                if is_empty_root {
                    let (tpl_img, ext) = cache.ensure_asif_template().map_err(|detail| {
                        Stop::Unattached(kernel_failure(ControlCode::Failed, "attach:apfs", detail))
                    })?;
                    let ws_img = cache.workspace_image_path(token.namespace, ext);
                    (ws_img, Some((tpl_img, None)), None, None, false)
                } else {
                    let synth_try = cache.load_template().and_then(|(tpl_path, tpl)| {
                        synthesize_root(&tpl, &base, operation.ports(), LOCAL_SYNTH_MAX_BYTES)
                            .map(|out| (tpl_path, out))
                    });
                    match synth_try {
                        Ok((tpl_path, SynthOutcome::Synthesized(img))) => {
                            if img.prefers_local_raw() {
                                let ws_img = cache.workspace_image_path(token.namespace, "raw");
                                img.write_local_raw(&tpl_path, &ws_img, operation.ports())
                                    .map_err(|detail| {
                                        let _ = fs::remove_file(&ws_img);
                                        Stop::Unattached(kernel_failure(
                                            ControlCode::Failed,
                                            "attach:apfs",
                                            detail,
                                        ))
                                    })?;
                                (ws_img, None, None, Some(img.manifest), false)
                            } else {
                                let ws_shadow =
                                    cache.workspace_image_path(token.namespace, "shadow");
                                let server =
                                    LazyHttpServer::start(Arc::new(img.backing), workspace.clone())
                                        .map_err(|detail| {
                                            Stop::Unattached(kernel_failure(
                                                ControlCode::Failed,
                                                "attach:apfs",
                                                detail,
                                            ))
                                        })?;
                                (ws_shadow, None, Some(server), Some(img.manifest), false)
                            }
                        }
                        Ok((_, SynthOutcome::Fallback)) | Err(_) => {
                            let tpl_raw = cache.ensure_template().map_err(|detail| {
                                Stop::Unattached(kernel_failure(
                                    ControlCode::Failed,
                                    "attach:apfs",
                                    detail,
                                ))
                            })?;
                            let ws_img = cache.workspace_image_path(token.namespace, "raw");
                            (ws_img, Some((tpl_raw, None)), None, None, false)
                        }
                    }
                }
            };

        let lazy_url = lazy_server.as_ref().map(LazyHttpServer::url);
        let warm_man_path = src_for_attach.as_ref().and_then(|(_, mp)| mp.clone());
        let clone_src_path = src_for_attach.as_ref().map(|(src, _)| src.clone());

        // Overlap in-process `DiskImages2` attach with Manifest load, serial
        // preparation, mount dir creation, and overlay `kernel_mount`.
        let (attach_res, prep_res) = std::thread::scope(|scope| {
            let cache_ref = cache.as_ref();
            let ws_ref = &ws_img;
            let clone_ref = clone_src_path.as_deref();
            let url_ref = lazy_url.as_deref();
            let attach_handle = std::thread::Builder::new()
                .name("layerfs-apfs-attach".into())
                .spawn_scoped(scope, move || {
                    if let Some(url) = url_ref {
                        cache_ref.attach_lazy_http(url, ws_ref)
                    } else if let Some(src) = clone_ref {
                        cache_ref.attach_local(src, ws_ref)
                    } else {
                        cache_ref.attach_existing(ws_ref)
                    }
                });

            let prep = (|| -> Result<(Option<Manifest>, layerfs_overlay::KernelMount), Stop> {
                let cached_manifest = match warm_man_path.as_deref() {
                    Some(man_path) => Some(Manifest::read_file(man_path).map_err(|e| {
                        Stop::Unattached(kernel_failure(
                            ControlCode::Failed,
                            "attach:apfs",
                            format!("read apfs manifest: {e}"),
                        ))
                    })?),
                    None => None,
                };
                if let Err(error) = operation.workspace().prepare_serials(operation.ports()) {
                    let failure = match operation.ports().failure() {
                        Ok(Some(cause)) => match cause.as_ref() {
                            crate::store::PortError::History(error) => {
                                Failure::History(error.clone())
                            }
                            _ => Failure::Workspace(error),
                        },
                        Ok(None) | Err(_) => Failure::Workspace(error),
                    };
                    return Err(unknown(failure));
                }
                if let Err(error) = (!adopted).then(|| fs::create_dir(&directory)).transpose() {
                    return Err(Stop::Unattached(kernel_failure(
                        ControlCode::Failed,
                        "attach:directory",
                        format!("mount directory {text}: {error}"),
                    )));
                }
                let mount = match self
                    .job(workspace.route(), |client: &crate::OwnerClient, route| {
                        client.kernel_mount(route, root_serial)
                    }) {
                    Ok(mount) => mount,
                    Err(failure) => {
                        remove(&directory);
                        return Err(unknown(failure));
                    }
                };
                Ok((cached_manifest, mount))
            })();

            let attach_out = match attach_handle {
                Ok(h) => h
                    .join()
                    .unwrap_or_else(|_| Err("apfs attach thread panicked".to_owned())),
                Err(e) => Err(format!("spawn apfs attach thread: {e}")),
            };
            (attach_out, prep)
        });

        let (cached_manifest, mount) = match prep_res {
            Ok(pair) => pair,
            Err(stop) => {
                if let Ok((dev, _)) = attach_res {
                    let _ = cache.eject_device(&dev, true);
                }
                if let Some(ref srv) = lazy_server {
                    srv.stop();
                }
                let _ = fs::remove_file(&ws_img);
                return Err(stop);
            }
        };

        let (dev_node, vol_dev) = match attach_res {
            Ok(pair) => pair,
            Err(detail) => {
                if let Some(ref srv) = lazy_server {
                    srv.stop();
                }
                let _ = fs::remove_file(&ws_img);
                remove(&directory);
                return Err(self.unwind_export(
                    workspace,
                    mount,
                    None,
                    kernel_failure(ControlCode::Failed, "attach:mount", detail),
                ));
            }
        };

        let known_manifest = prebuilt_manifest.or(cached_manifest);
        let has_user_fseventsd = known_manifest
            .as_ref()
            .is_some_and(|m| m.entries.contains_key(b".fseventsd".as_slice()));
        if let Err(detail) = cache.mount_volume(&vol_dev, &directory, has_user_fseventsd) {
            let _ = cache.eject_device(&dev_node, true);
            if let Some(ref srv) = lazy_server {
                srv.stop();
            }
            let _ = fs::remove_file(&ws_img);
            remove(&directory);
            return Err(self.unwind_export(
                workspace,
                mount,
                None,
                kernel_failure(ControlCode::Failed, "attach:mount", detail),
            ));
        }

        let mut manifest = match known_manifest {
            Some(m) => m,
            None => match materialize_root(&base, operation.ports(), &directory) {
                Ok(m) => {
                    if !m.entries.contains_key(b".fseventsd".as_slice()) {
                        strip_macos_fseventsd(&directory);
                    }
                    m
                }
                Err(detail) => {
                    let _ = cache.detach_image(&directory, &dev_node, true);
                    if let Some(ref srv) = lazy_server {
                        srv.stop();
                    }
                    let _ = fs::remove_file(&ws_img);
                    remove(&directory);
                    return Err(self.unwind_export(
                        workspace,
                        mount,
                        None,
                        kernel_failure(ControlCode::Failed, "attach:apfs", detail),
                    ));
                }
            },
        };
        drop(operation);

        let had_whiteouts = match self.apply_bind_whiteouts(workspace, &directory, &mut manifest) {
            Ok(had) => had,
            Err(detail) => {
                let _ = cache.detach_image(&directory, &dev_node, true);
                if let Some(ref srv) = lazy_server {
                    srv.stop();
                }
                let _ = fs::remove_file(&ws_img);
                remove(&directory);
                return Err(self.unwind_export(
                    workspace,
                    mount,
                    None,
                    kernel_failure(ControlCode::Failed, "attach:apfs", detail),
                ));
            }
        };

        let promote_on_clean = if !is_warm && !had_whiteouts && lazy_server.is_none() {
            Some(root_id)
        } else {
            None
        };

        let apfs = Arc::new(ApfsExport::new(
            dev_node,
            directory,
            ws_img,
            cache.clone(),
            lazy_server,
            root_id,
            manifest,
            promote_on_clean,
            !had_whiteouts,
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
    /// Returns `Ok(true)` if any whiteout was applied.
    fn apply_bind_whiteouts(
        &self,
        workspace: &BoundWorkspace,
        mount_point: &Path,
        manifest: &mut Manifest,
    ) -> Result<bool, String> {
        let route = workspace.route();
        let state = self
            .job(route, |client, route| client.observe_state(route))
            .map_err(|e| format!("apfs bind state: {e:?}"))?;
        if state.dirty_directory_entries == 0 {
            return Ok(false);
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
        if hidden.is_empty() {
            return Ok(false);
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
                        && k.get(rel.len()).copied() == Some(b'/'))
            });
        }
        Ok(true)
    }

    /// Returns the `ApfsExport` attached to `token`, if any.
    pub(crate) fn apfs_export(
        &self,
        token: WorkspaceToken,
    ) -> Result<Option<Arc<ApfsExport>>, Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound(&entries, token)?;
        Ok(match &value.kernel {
            Kernel::Exported(exported) => match &exported.backend {
                ExportBackend::Apfs(apfs) => Some(apfs.clone()),
                ExportBackend::Nfs(_) => None,
            },
            _ => None,
        })
    }

    /// Returns the `(ApfsExport, BoundWorkspace)` mounted at `directory`, if any.
    pub(crate) fn apfs_export_by_directory(
        &self,
        directory: &str,
    ) -> Result<Option<ApfsTarget>, Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        Ok(entries.values().find_map(|entry| match entry {
            Entry::Bound(value) => match &value.kernel {
                Kernel::Exported(exported) if exported.ready.directory == directory => {
                    match &exported.backend {
                        ExportBackend::Apfs(apfs) => Some((apfs.clone(), value.workspace.clone())),
                        ExportBackend::Nfs(_) => None,
                    }
                }
                _ => None,
            },
            Entry::Binding => None,
        }))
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
        let adopted = exported.adopted;
        apfs.finish_after_detach(promote, adopted);
        self.teardown_apfs_control(token, &workspace, exported, None)?;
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
        let adopted = exported.adopted;
        apfs.finish_after_detach(None, adopted);
        let work = self.teardown_apfs_control(token, &workspace, exported, Some(facts.clone()))?;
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

    fn teardown_apfs_control(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        exported: Exported,
        forced: Option<ForcedFacts>,
    ) -> Result<MountWork, Failure> {
        let Exported {
            backend,
            mount,
            ready,
            ..
        } = exported;
        let apfs = match backend {
            ExportBackend::Apfs(apfs) => apfs,
            ExportBackend::Nfs(_) => unreachable!("teardown_apfs called on nfs"),
        };
        let work = apfs.work();
        self.export_phase(token, MountPhase::Draining, Some(work));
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

fn join_rel_path(root: &Path, rel: &[u8]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split(|b| *b == b'/') {
        p.push(OsStr::from_bytes(part));
    }
    p
}
