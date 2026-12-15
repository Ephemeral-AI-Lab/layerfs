//! `Service` attach, direct commit, inspection, unmount and forced teardown
//! for macOS APFSX sparse-raw Workspaces.
use super::{
    image::{content_cache_key, ApfsCache, DetachOutcome},
    lazy_http::LazyHttpServer,
    manifest::Manifest,
    materialize::{join_rel, materialize_root},
    oracle::LazyScanOracle,
    pool::PooledLease,
    prime::{classify_flat_root, ColdNfsRoute, FlatRootKind},
    serving::{ApfsExport, UnionClearer},
    synth::{open_aux_pool, synthesize_root, SynthOutcome, LOCAL_SYNTH_MAX_BYTES},
    wal_roots::ActiveWalPin,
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

pub(in crate::workspace) enum ApfsAttach {
    Exported(Exported),
    ColdNfs(Option<(layerfs_content::ObjectId, Option<u64>)>, u64),
}

impl Service {
    pub(in crate::workspace) fn try_attach_apfs(
        &self,
        serving: &ExportServing,
        apfs: &Arc<ApfsCache>,
        target: (WorkspaceToken, Option<&str>, Option<&str>),
        workspace: &Arc<BoundWorkspace>,
    ) -> Result<ApfsAttach, Stop> {
        match apfs.cold_nfs_route(workspace) {
            ColdNfsRoute::ColdNfsPrime {
                cache_key,
                root_serial,
                base_logical,
            } => {
                apfs.discard_prestaged_root();
                Ok(ApfsAttach::ColdNfs(
                    Some((cache_key, base_logical)),
                    root_serial,
                ))
            }
            ColdNfsRoute::IncompatibleNfs { root_serial } => {
                apfs.discard_prestaged_root();
                Ok(ApfsAttach::ColdNfs(None, root_serial))
            }
            ColdNfsRoute::Apfs => self.attach_apfs(serving, apfs, target, workspace),
        }
    }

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
    ) -> Result<ApfsAttach, Stop> {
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
        let root_id = content_cache_key(&base);
        let active_wal_pin = ActiveWalPin::new(cache.clone(), root_id);

        enum AttachJob {
            Immediate(AttachedTarget),
            PoolEmpty,
            CloneLocal(PathBuf),
            ExistingLocal,
            LazyUrl(String),
        }

        let mut ws_img = PathBuf::new();
        let mut warm_man_path: Option<PathBuf> = None;
        let mut prebuilt_manifest: Option<Arc<Manifest>> = None;
        let mut lazy_server: Option<Arc<LazyHttpServer>> = None;
        let mut lazy_oracle: Option<Arc<LazyScanOracle>> = None;
        let mut is_warm = false;
        let mut is_parked = false;
        let mut is_tiny16k = false;
        let mut claimed_prestaged_root = false;

        let attach_job = if let Some(parked) = cache.pool().take_parked(root_id) {
            ws_img = parked.image_path;
            prebuilt_manifest = Some(parked.manifest);
            is_warm = true;
            is_parked = true;
            AttachJob::Immediate((parked.dev_node, parked.vol_dev, None))
        } else if let Some((base_img, man_path)) = cache.cached_base_paths(root_id) {
            let ext = if base_img.extension().and_then(|e| e.to_str()) == Some("asif") {
                "asif"
            } else {
                "raw"
            };
            ws_img = cache.workspace_image_path(token.namespace, ext);
            warm_man_path = Some(man_path);
            is_warm = true;
            match (ext == "raw")
                .then(|| cache.take_prestaged_root(root_id, &ws_img))
                .flatten()
            {
                Some((whole, vol)) => {
                    claimed_prestaged_root = true;
                    AttachJob::Immediate((whole, vol, None))
                }
                None => AttachJob::CloneLocal(base_img),
            }
        } else if let Some(primed) = cache.get_primed_lazy(root_id) {
            ws_img = cache.workspace_image_path(token.namespace, "shadow");
            let (server, tracker) = LazyHttpServer::start(primed.backing, workspace.clone())
                .map_err(|detail| {
                    Stop::Unattached(kernel_failure(ControlCode::Failed, "attach:apfs", detail))
                })?;
            let url = server.url();
            lazy_server = Some(Arc::new(server));
            lazy_oracle = primed
                .lazy_oracle
                .map(|spec| Arc::new(spec.bind_arc(tracker)));
            prebuilt_manifest = Some(primed.manifest);
            AttachJob::LazyUrl(url)
        } else {
            match classify_flat_root(&base, root_serial, operation.ports(), false).0 {
                FlatRootKind::Empty => AttachJob::PoolEmpty,
                FlatRootKind::Tiny16k => {
                    is_tiny16k = true;
                    ws_img = cache.workspace_image_path(token.namespace, "raw");
                    if let Some((whole, vol)) = cache.take_prestaged_tiny16k(&ws_img) {
                        AttachJob::Immediate((whole, vol, None))
                    } else {
                        let tpl_16k = cache.ensure_16k_raw_template().map_err(|detail| {
                            Stop::Unattached(attach_apfs_failure("attach:apfs", detail))
                        })?;
                        AttachJob::CloneLocal(tpl_16k)
                    }
                }
                FlatRootKind::General => {
                    let max_aux = std::thread::available_parallelism()
                        .map(usize::from)
                        .unwrap_or(4)
                        .clamp(4, 8);
                    let aux_pool = open_aux_pool(workspace, max_aux);
                    let base_logical = workspace.base_logical();
                    // Overlapped fast path for known lazy roots (> 160 MiB):
                    // launch `diskimagesiod` + `HEAD /image.raw` concurrently
                    // with `synthesize_root`, then unblock `GET blk 0` the
                    // instant synthesis completes.
                    let overlapped = if base_logical.is_some_and(|n| n > LOCAL_SYNTH_MAX_BYTES) {
                        try_overlapped_lazy_attach(
                            cache,
                            workspace,
                            &base,
                            &aux_pool,
                            operation.ports(),
                            token.namespace,
                        )
                    } else {
                        None
                    };
                    if let Some((shadow_path, srv, oracle, manifest, dev, vol)) = overlapped {
                        ws_img = shadow_path;
                        lazy_server = Some(srv);
                        lazy_oracle = oracle;
                        prebuilt_manifest = Some(manifest);
                        AttachJob::Immediate((dev, vol, None))
                    } else {
                        let synth_try = cache.load_64g_template().and_then(|(tpl_path, tpl)| {
                            synthesize_root(
                                &tpl,
                                &base,
                                &aux_pool,
                                operation.ports(),
                                LOCAL_SYNTH_MAX_BYTES,
                            )
                            .map(|out| (tpl_path, out))
                        });
                        match synth_try {
                            Ok((tpl_path, SynthOutcome::Synthesized(img))) => {
                                if img.prefers_local_raw() {
                                    ws_img = cache.workspace_image_path(token.namespace, "raw");
                                    img.write_local_raw(
                                        &tpl_path,
                                        &ws_img,
                                        &aux_pool,
                                        operation.ports(),
                                    )
                                    .map_err(|detail| {
                                        let _ = fs::remove_file(&ws_img);
                                        Stop::Unattached(attach_apfs_failure("attach:apfs", detail))
                                    })?;
                                    prebuilt_manifest = Some(Arc::new(img.manifest));
                                    AttachJob::ExistingLocal
                                } else {
                                    ws_img = cache.workspace_image_path(token.namespace, "shadow");
                                    let (server, tracker) = LazyHttpServer::start(
                                        Arc::new(img.backing),
                                        workspace.clone(),
                                    )
                                    .map_err(|detail| {
                                        Stop::Unattached(kernel_failure(
                                            ControlCode::Failed,
                                            "attach:apfs",
                                            detail,
                                        ))
                                    })?;
                                    let url = server.url();
                                    lazy_server = Some(Arc::new(server));
                                    lazy_oracle =
                                        img.lazy_oracle.map(|spec| Arc::new(spec.bind(tracker)));
                                    prebuilt_manifest = Some(Arc::new(img.manifest));
                                    AttachJob::LazyUrl(url)
                                }
                            }
                            Ok((_, SynthOutcome::Unsupported(reason)))
                                if !reason.can_materialize() =>
                            {
                                cache.discard_prestaged_root();
                                cache.mark_prime_failed(root_id);
                                drop(operation);
                                let _ = self.hold_target(token, None);
                                return Ok(ApfsAttach::ColdNfs(None, root_serial));
                            }
                            Ok((
                                _,
                                SynthOutcome::NeedsLargerTemplate | SynthOutcome::Unsupported(_),
                            ))
                            | Err(_) => {
                                let tpl_raw = cache.ensure_64g_template().map_err(|detail| {
                                    Stop::Unattached(attach_apfs_failure("attach:apfs", detail))
                                })?;
                                ws_img = cache.workspace_image_path(token.namespace, "raw");
                                AttachJob::CloneLocal(tpl_raw)
                            }
                        }
                    }
                }
            }
        };

        // Overlap in-process `DiskImages2` attach with Manifest load, serial
        // preparation, overlay `kernel_mount`, and ejection of any unclaimed
        // pre-staged cached root.
        let (attach_res, prep_res) = std::thread::scope(|scope| {
            let cache_ref = cache.as_ref();
            let discard_handle =
                (!claimed_prestaged_root && cache_ref.has_prestaged_root()).then(|| {
                    std::thread::Builder::new()
                        .name("layerfs-apfs-discard-root".into())
                        .spawn_scoped(scope, move || cache_ref.discard_prestaged_root())
                });
            if matches!(discard_handle, Some(Err(_))) {
                cache_ref.discard_prestaged_root();
            }
            let ws_ref = &ws_img;
            let attach_handle = match attach_job {
                AttachJob::Immediate(ready) => Ok(EitherAttach::Immediate(ready)),
                job => std::thread::Builder::new()
                    .name("layerfs-apfs-attach".into())
                    .spawn_scoped(
                        scope,
                        move || -> Result<(String, String, Option<PooledLease>), String> {
                            match job {
                                AttachJob::PoolEmpty => {
                                    let lease = cache_ref.pool().acquire_empty(cache_ref)?;
                                    Ok((lease.dev_node.clone(), lease.vol_dev.clone(), Some(lease)))
                                }
                                AttachJob::CloneLocal(src) => {
                                    let (d, v) = cache_ref.attach_local(&src, ws_ref)?;
                                    Ok((d, v, None))
                                }
                                AttachJob::ExistingLocal => {
                                    let (d, v) = cache_ref.attach_existing(ws_ref)?;
                                    Ok((d, v, None))
                                }
                                AttachJob::LazyUrl(url) => {
                                    let (d, v) = cache_ref.attach_lazy_http(&url, ws_ref)?;
                                    Ok((d, v, None))
                                }
                                AttachJob::Immediate(_) => unreachable!(),
                            }
                        },
                    )
                    .map(EitherAttach::Spawned),
            };

            let prep =
                (|| -> Result<(Option<Arc<Manifest>>, layerfs_overlay::KernelMount), Stop> {
                    let cached_manifest = match warm_man_path.as_deref() {
                        Some(man_path) => {
                            Some(cache_ref.load_cached_manifest(root_id, man_path).map_err(
                                |e| {
                                    Stop::Unattached(kernel_failure(
                                        ControlCode::Failed,
                                        "attach:apfs",
                                        format!("read apfs manifest: {e}"),
                                    ))
                                },
                            )?)
                        }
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
                    let mount =
                        match self.job(workspace.route(), |client: &crate::OwnerClient, route| {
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
                        let _ = cache.eject_device(&dev, false);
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
                    attach_apfs_failure("attach:mount", detail),
                ));
            }
        };
        if let Some(ref lease) = pooled_lease {
            ws_img = lease.image_path.clone();
        }

        let known_manifest = prebuilt_manifest.or(cached_manifest);
        let clear_union = !is_parked && pooled_lease.is_none() && !is_tiny16k;
        let mounted_union = match cache.mount_volume(&vol_dev, &directory, false) {
            Ok(mounted_union) => mounted_union,
            Err(detail) => {
                if let Some(lease) = pooled_lease {
                    cache.pool().release_empty(lease, true, cache);
                } else {
                    let _ = cache.eject_device(&dev_node, false);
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
        };
        let union_clearer =
            (clear_union && mounted_union).then(|| UnionClearer::spawn(directory.clone()));

        let mut manifest = match known_manifest {
            Some(m) => m,
            None => match materialize_root(&base, operation.ports(), &directory) {
                Ok(m) => Arc::new(m),
                Err(detail) => {
                    drop(union_clearer);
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
                        attach_apfs_failure("attach:apfs", detail),
                    ));
                }
            },
        };
        drop(operation);

        let had_whiteouts = match self.apply_bind_whiteouts(workspace, &directory, &mut manifest) {
            Ok(had) => had,
            Err(detail) => {
                drop(union_clearer);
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
        let pristine_vol_stamp = (!had_whiteouts)
            .then(|| layerfs_os::process::volume_mod_stamp(&directory).ok())
            .flatten();

        let apfs = Arc::new(ApfsExport::new(
            dev_node,
            vol_dev,
            directory,
            ws_img,
            cache.clone(),
            lazy_server,
            lazy_oracle,
            pooled_lease,
            union_clearer,
            allow_park,
            pristine_empty_pool,
            pristine_vol_stamp,
            root_id,
            active_wal_pin,
            manifest,
            promote_on_clean,
        ));
        Ok(ApfsAttach::Exported(Exported {
            backend: ExportBackend::Apfs(apfs),
            mount,
            ready: receipt(token, text.clone(), mount, 0),
            tracked: serving.config().mount_table.is_none()
                || serving.is_mounted(&text).unwrap_or(false),
            adopted,
        }))
    }

    /// Removes from the freshly mounted APFSX volume any base paths hidden by
    /// `remove_file` marker whiteouts that `bind` wrote into the overlay.
    /// Returns `Ok(true)` if any whiteout was applied.
    fn apply_bind_whiteouts(
        &self,
        workspace: &BoundWorkspace,
        mount_point: &Path,
        manifest: &mut Arc<Manifest>,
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
        let manifest_mut = Arc::make_mut(manifest);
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
            manifest_mut.entries.retain(|k, _| {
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
        let async_eject =
            !apfs.is_pooled() && plan.park_root.is_none() && plan.promote_root.is_none();
        match apfs.detach(false, plan.park_root.is_some(), async_eject) {
            DetachOutcome::Detached => {}
            DetachOutcome::Busy(detail) => {
                apfs.resume_union_clear();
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
                    apfs.resume_union_clear();
                    let exported = export_guard.disarm();
                    return Err(self.keep_export(
                        token,
                        TeardownStage::Detach,
                        format!("client unmount: {detail}"),
                        exported,
                        None,
                        true,
                    ));
                }
            }
        }
        let exported = export_guard.disarm();
        let adopted = exported.adopted;
        apfs.finish_after_detach(Some(plan), adopted, async_eject.then_some(false));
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
        let async_eject = !apfs.is_pooled();
        match apfs.detach(true, false, async_eject) {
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
                    apfs.resume_union_clear();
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
                        true,
                    ));
                }
            }
        }
        facts.detach = DetachDisposition::Detached;
        let exported = export_guard.disarm();
        let adopted = exported.adopted;
        apfs.finish_after_detach(None, adopted, async_eject.then_some(true));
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
                    helper_ended: false,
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

type OverlappedLazy = (
    PathBuf,
    Arc<LazyHttpServer>,
    Option<Arc<LazyScanOracle>>,
    Arc<Manifest>,
    String,
    String,
);

/// Starts `LazyHttpServer` in `Pending` state and launches `attach_lazy_http`
/// concurrently with `synthesize_root` for roots known to exceed
/// `LOCAL_SYNTH_MAX_BYTES`, overlapping `diskimagesiod` XPC launch and `HEAD`
/// with B-tree synthesis. Returns `None` on fallback or error after full cleanup.
fn try_overlapped_lazy_attach(
    cache: &ApfsCache,
    workspace: &Arc<BoundWorkspace>,
    base: &layerfs_vfs::BaseView,
    aux_pool: &[crate::store::AuxStoreReader],
    ports: &crate::store::StorePorts,
    namespace: i64,
) -> Option<OverlappedLazy> {
    let (_, tpl) = cache.load_64g_template().ok()?;
    let server = Arc::new(LazyHttpServer::start_pending(tpl.total_bytes, workspace.clone()).ok()?);
    let url = server.url();
    let shadow_path = cache.workspace_image_path(namespace, "shadow");

    let (attach_res, synth_out) = std::thread::scope(|scope| {
        let shadow_ref = &shadow_path;
        let url_ref = &url;
        let attach_handle = std::thread::Builder::new()
            .name("layerfs-apfs-lazy-attach".into())
            .spawn_scoped(scope, move || cache.attach_lazy_http(url_ref, shadow_ref))
            .ok();
        let Some(handle) = attach_handle else {
            server.fail_pending();
            return (Err("spawn lazy attach".to_owned()), None);
        };
        let synth = match synthesize_root(&tpl, base, aux_pool, ports, LOCAL_SYNTH_MAX_BYTES) {
            Ok(SynthOutcome::Synthesized(img)) if !img.prefers_local_raw() => {
                let tracker = server.publish_backing(Arc::new(img.backing));
                let oracle = img.lazy_oracle.map(|spec| Arc::new(spec.bind(tracker)));
                Some((oracle, Arc::new(img.manifest)))
            }
            _ => {
                server.fail_pending();
                None
            }
        };
        let attach = handle
            .join()
            .unwrap_or_else(|_| Err("lazy attach panicked".to_owned()));
        (attach, synth)
    });

    match (attach_res, synth_out) {
        (Ok((dev, vol)), Some((oracle, manifest))) => {
            Some((shadow_path, server, oracle, manifest, dev, vol))
        }
        (Ok((dev, _)), None) => {
            let _ = cache.eject_device(&dev, false);
            server.stop();
            let _ = fs::remove_file(&shadow_path);
            None
        }
        (Err(_), _) => {
            server.stop();
            let _ = fs::remove_file(&shadow_path);
            None
        }
    }
}

fn attach_apfs_failure(stage: &'static str, detail: String) -> Failure {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("no space left on device") || lower.contains("os error 28") {
        kernel_failure(
            ControlCode::Capacity,
            stage,
            format!(
                "{detail}; workspace APFSX virtual volume (64 GiB default, or 16 GiB on older cached root images) or host disk is full — inspect with `df -h`, clean build artifacts (target/ or DerivedData) or direct them outside the workspace, and if `df -h` shows 16Gi on a cached root mount clear `<machine>/apfs-cache/roots/` and remount (legacy 16 GiB template-16k.raw upgrades automatically on Empty/Tiny16k mount)"
            ),
        )
    } else {
        kernel_failure(ControlCode::Failed, stage, detail)
    }
}

fn join_rel_path(root: &Path, rel: &[u8]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split(|b| *b == b'/') {
        p.push(OsStr::from_bytes(part));
    }
    p
}
