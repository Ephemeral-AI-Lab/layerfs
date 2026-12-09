//! `Service` attach, direct commit, inspection, unmount and forced teardown
//! for macOS APFSX sparse-raw Workspaces.
use super::{
    image::{ApfsCache, DetachOutcome},
    lazy_http::LazyHttpServer,
    manifest::Manifest,
    materialize::{join_rel, materialize_root},
    pool::PooledLease,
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

        enum AttachSource {
            Parked {
                dev_node: String,
                vol_dev: String,
                ws_img: PathBuf,
                manifest: Manifest,
            },
            PooledEmpty,
            CloneLocal {
                ws_img: PathBuf,
                src_img: PathBuf,
                man_path: Option<PathBuf>,
                is_warm: bool,
            },
            ExistingLocal {
                ws_img: PathBuf,
                manifest: Manifest,
            },
            LazyHttp {
                ws_shadow: PathBuf,
                server: LazyHttpServer,
                manifest: Manifest,
            },
        }

        let source = if let Some(parked) = cache.pool().take_parked(root_id) {
            AttachSource::Parked {
                dev_node: parked.dev_node,
                vol_dev: parked.vol_dev,
                ws_img: parked.image_path,
                manifest: parked.manifest,
            }
        } else if let Some((base_img, man_path)) = cache.cached_base_paths(root_id) {
            let ext = if base_img.extension().and_then(|e| e.to_str()) == Some("asif") {
                "asif"
            } else {
                "raw"
            };
            let ws_img = cache.workspace_image_path(token.namespace, ext);
            AttachSource::CloneLocal {
                ws_img,
                src_img: base_img,
                man_path: Some(man_path),
                is_warm: true,
            }
        } else {
            match classify_flat_root(&base, root_serial, operation.ports()) {
                FlatRootKind::Empty => AttachSource::PooledEmpty,
                FlatRootKind::Tiny16k => {
                    let tpl_16k = cache.ensure_16k_raw_template().map_err(|detail| {
                        Stop::Unattached(kernel_failure(ControlCode::Failed, "attach:apfs", detail))
                    })?;
                    let ws_img = cache.workspace_image_path(token.namespace, "raw");
                    AttachSource::CloneLocal {
                        ws_img,
                        src_img: tpl_16k,
                        man_path: None,
                        is_warm: false,
                    }
                }
                FlatRootKind::General => {
                    // Cold cache miss: synthetic local `.raw` (<= cutoff), synthetic lazy
                    // HTTP+Shadow (> cutoff, zero eager file materialization), or fallback.
                    let synth_try = cache.load_template().and_then(|(tpl_path, tpl)| {
                        synthesize_root(
                            &tpl,
                            &base,
                            workspace,
                            operation.ports(),
                            LOCAL_SYNTH_MAX_BYTES,
                        )
                        .map(|out| (tpl_path, out))
                    });
                    match synth_try {
                        Ok((tpl_path, SynthOutcome::Synthesized(img))) => {
                            if img.prefers_local_raw() {
                                let ws_img = cache.workspace_image_path(token.namespace, "raw");
                                img.write_local_raw(
                                    &tpl_path,
                                    &ws_img,
                                    workspace,
                                    operation.ports(),
                                )
                                .map_err(|detail| {
                                    let _ = fs::remove_file(&ws_img);
                                    Stop::Unattached(kernel_failure(
                                        ControlCode::Failed,
                                        "attach:apfs",
                                        detail,
                                    ))
                                })?;
                                AttachSource::ExistingLocal {
                                    ws_img,
                                    manifest: img.manifest,
                                }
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
                                AttachSource::LazyHttp {
                                    ws_shadow,
                                    server,
                                    manifest: img.manifest,
                                }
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
                            AttachSource::CloneLocal {
                                ws_img,
                                src_img: tpl_raw,
                                man_path: None,
                                is_warm: false,
                            }
                        }
                    }
                }
            }
        };

        let is_parked = matches!(source, AttachSource::Parked { .. });
        let (mut ws_img, warm_man_path, mut prebuilt_manifest, mut lazy_server, is_warm) =
            match &source {
                AttachSource::Parked { ws_img, .. } => (ws_img.clone(), None, None, None, true),
                AttachSource::PooledEmpty => (PathBuf::new(), None, None, None, false),
                AttachSource::CloneLocal {
                    ws_img,
                    man_path,
                    is_warm,
                    ..
                } => (ws_img.clone(), man_path.clone(), None, None, *is_warm),
                AttachSource::ExistingLocal { ws_img, .. } => {
                    (ws_img.clone(), None, None, None, false)
                }
                AttachSource::LazyHttp { ws_shadow, .. } => {
                    (ws_shadow.clone(), None, None, None, false)
                }
            };
        let mut source_opt = Some(source);
        let attach_plan = match source_opt.take().expect("source") {
            AttachSource::Parked {
                dev_node,
                vol_dev,
                ws_img: p_img,
                manifest,
            } => {
                ws_img = p_img;
                prebuilt_manifest = Some(manifest);
                Err((dev_node, vol_dev, None::<PooledLease>))
            }
            AttachSource::PooledEmpty => Ok((None, None, true)),
            AttachSource::CloneLocal { src_img, .. } => Ok((Some(src_img), None, false)),
            AttachSource::ExistingLocal { manifest, .. } => {
                prebuilt_manifest = Some(manifest);
                Ok((None, None, false))
            }
            AttachSource::LazyHttp {
                server, manifest, ..
            } => {
                let url = server.url();
                lazy_server = Some(server);
                prebuilt_manifest = Some(manifest);
                Ok((None, Some(url), false))
            }
        };

        // Overlap in-process `DiskImages2` attach (or pool lease) with Manifest
        // load, serial preparation, mount dir creation, and overlay `kernel_mount`.
        let (attach_res, prep_res) = std::thread::scope(|scope| {
            let cache_ref = cache.as_ref();
            let ws_ref = &ws_img;
            let attach_handle = match attach_plan {
                Err(ready) => Ok(EitherAttach::Immediate(ready)),
                Ok((clone_src, lazy_url, use_pool)) => std::thread::Builder::new()
                    .name("layerfs-apfs-attach".into())
                    .spawn_scoped(
                        scope,
                        move || -> Result<(String, String, Option<PooledLease>), String> {
                            if use_pool {
                                let lease = cache_ref.pool().acquire_empty(cache_ref)?;
                                Ok((lease.dev_node.clone(), lease.vol_dev.clone(), Some(lease)))
                            } else if let Some(url) = lazy_url.as_deref() {
                                let (d, v) = cache_ref.attach_lazy_http(url, ws_ref)?;
                                Ok((d, v, None))
                            } else if let Some(src) = clone_src.as_deref() {
                                let (d, v) = cache_ref.attach_local(src, ws_ref)?;
                                Ok((d, v, None))
                            } else {
                                let (d, v) = cache_ref.attach_existing(ws_ref)?;
                                Ok((d, v, None))
                            }
                        },
                    )
                    .map(EitherAttach::Spawned),
            };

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
                Ok(EitherAttach::Immediate(ready)) => Ok(ready),
                Ok(EitherAttach::Spawned(h)) => h
                    .join()
                    .unwrap_or_else(|_| Err("apfs attach thread panicked".to_owned())),
                Err(e) => Err(format!("spawn apfs attach thread: {e}")),
            };
            (attach_out, prep)
        });

        let (cached_manifest, mount) = match prep_res {
            Ok(pair) => pair,
            Err(stop) => {
                if let Ok((dev, _, pooled)) = attach_res {
                    if let Some(lease) = pooled {
                        cache.pool().release_empty(lease, true, cache);
                    } else {
                        let _ = cache.eject_device(&dev, true);
                    }
                }
                if let Some(ref srv) = lazy_server {
                    srv.stop();
                }
                if !ws_img.as_os_str().is_empty() {
                    let _ = fs::remove_file(&ws_img);
                }
                return Err(stop);
            }
        };

        let (dev_node, vol_dev, pooled_lease) = match attach_res {
            Ok(triple) => triple,
            Err(detail) => {
                if let Some(ref srv) = lazy_server {
                    srv.stop();
                }
                if !ws_img.as_os_str().is_empty() {
                    let _ = fs::remove_file(&ws_img);
                }
                remove(&directory);
                return Err(self.unwind_export(
                    workspace,
                    mount,
                    None,
                    kernel_failure(ControlCode::Failed, "attach:mount", detail),
                ));
            }
        };
        if let Some(ref lease) = pooled_lease {
            ws_img = lease.image_path.clone();
        }

        let known_manifest = prebuilt_manifest.or(cached_manifest);
        let clear_union = !is_parked && !pooled_lease.as_ref().is_some_and(|l| l.reused);
        if let Err(detail) = cache.mount_volume(&vol_dev, &directory, clear_union) {
            if let Some(lease) = pooled_lease {
                cache.pool().release_empty(lease, true, cache);
            } else {
                let _ = cache.eject_device(&dev_node, true);
                let _ = fs::remove_file(&ws_img);
            }
            if let Some(ref srv) = lazy_server {
                srv.stop();
            }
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
                Ok(m) => m,
                Err(detail) => {
                    if let Some(lease) = pooled_lease {
                        let _ = cache.unmount_only(&directory, true);
                        cache.pool().release_empty(lease, false, cache);
                    } else {
                        let _ = cache.detach_image(&directory, &dev_node, true);
                        let _ = fs::remove_file(&ws_img);
                    }
                    if let Some(ref srv) = lazy_server {
                        srv.stop();
                    }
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
                if let Some(lease) = pooled_lease {
                    let _ = cache.unmount_only(&directory, true);
                    cache.pool().release_empty(lease, false, cache);
                } else {
                    let _ = cache.detach_image(&directory, &dev_node, true);
                    let _ = fs::remove_file(&ws_img);
                }
                if let Some(ref srv) = lazy_server {
                    srv.stop();
                }
                remove(&directory);
                return Err(self.unwind_export(
                    workspace,
                    mount,
                    None,
                    kernel_failure(ControlCode::Failed, "attach:apfs", detail),
                ));
            }
        };

        let allow_park = !had_whiteouts && lazy_server.is_none() && pooled_lease.is_none();
        let pristine_empty_pool =
            !had_whiteouts && pooled_lease.is_some() && manifest.entries.is_empty();
        let promote_on_clean = if !is_warm && allow_park {
            Some(root_id)
        } else {
            None
        };
        let pristine_vol_stamp = if allow_park || pristine_empty_pool {
            layerfs_os::process::volume_mod_stamp(&directory).ok()
        } else {
            None
        };

        let apfs = Arc::new(ApfsExport::new(
            dev_node,
            vol_dev,
            directory,
            ws_img,
            cache.clone(),
            lazy_server,
            pooled_lease,
            allow_park,
            pristine_empty_pool,
            pristine_vol_stamp,
            root_id,
            manifest,
            promote_on_clean,
        ));
        Ok(Exported {
            backend: ExportBackend::Apfs(apfs),
            mount,
            ready: receipt(token, text.clone(), mount, 0),
            tracked: serving.config().mount_table.is_none()
                || serving.is_mounted(&text).unwrap_or(false),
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
        discard: bool,
    ) -> Result<Success, Failure> {
        let apfs = match &export_guard.exported().backend {
            ExportBackend::Apfs(apfs) => apfs.clone(),
            ExportBackend::Nfs(_) => unreachable!("unmount_apfs called on nfs"),
        };
        let plan = apfs.prepare_detach_plan(discard);
        match apfs.detach(false, plan.park_root.is_some()) {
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
        apfs.finish_after_detach(Some(plan), adopted);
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
        match apfs.detach(true, false) {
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

type AttachedTarget = (String, String, Option<PooledLease>);

enum EitherAttach<'scope> {
    Immediate(AttachedTarget),
    Spawned(std::thread::ScopedJoinHandle<'scope, Result<AttachedTarget, String>>),
}

enum FlatRootKind {
    Empty,
    Tiny16k,
    General,
}

/// Classifies `base` into 0-entry empty roots (served from the 16 KiB multi-volume
/// pool), tiny flat roots (`1..=16` root files `<= 1 MiB`, no subdirectories;
/// served on 16 KiB sparse `.raw` and promoted/parked when clean), or general trees.
fn classify_flat_root(
    base: &layerfs_vfs::BaseView,
    root_serial: u64,
    ports: &crate::store::StorePorts,
) -> FlatRootKind {
    let Ok(page) = base.list_after_bytes(root_serial, None, 17, 4096) else {
        return FlatRootKind::General;
    };
    if page.entries.is_empty() {
        return FlatRootKind::Empty;
    }
    if page.entries.len() > 16 || page.continuation.is_some() {
        return FlatRootKind::General;
    }
    let serials: Vec<u64> = page.entries.iter().map(|(_, s)| *s).collect();
    let Ok(inodes) = base.values(&serials) else {
        return FlatRootKind::General;
    };
    let mut file_roots = Vec::new();
    for entry in inodes {
        let Some(inode) = entry else {
            return FlatRootKind::General;
        };
        match inode.kind {
            layerfs_content::inode_leaf::InodeKind::Directory => return FlatRootKind::General,
            layerfs_content::inode_leaf::InodeKind::RegularFile => {
                file_roots.push(inode.content_root);
            }
            layerfs_content::inode_leaf::InodeKind::Symlink => {}
        }
    }
    if file_roots.is_empty() {
        return FlatRootKind::Tiny16k;
    }
    let Ok(lengths) = ports.file_lengths(&file_roots) else {
        return FlatRootKind::General;
    };
    let total: u64 = lengths
        .into_iter()
        .fold(0u64, |acc, n| acc.saturating_add(n));
    if total <= 1024 * 1024 {
        FlatRootKind::Tiny16k
    } else {
        FlatRootKind::General
    }
}

fn join_rel_path(root: &Path, rel: &[u8]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split(|b| *b == b'/') {
        p.push(OsStr::from_bytes(part));
    }
    p
}
