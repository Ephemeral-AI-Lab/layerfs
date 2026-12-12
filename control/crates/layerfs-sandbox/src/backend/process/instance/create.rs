//! One process Sandbox start (macOS, and the host environment on Linux):
//! its private directory, its 0600 setup, one spawn of the daemon in its
//! own process group (macOS) or session (Linux) and its listener line, the twin of the namespaces backend's
//! `instance/create.rs`. Nothing is retried, and a failure returns what it
//! made so the caller can end and delete it once.
use super::handle::Sandbox;
use crate::spawn::{listener, search_path::host_search_path, Local, LocalPaths, LocalPhase};
use crate::RuntimeError;
use layerfs_os::process::LocalProcess;
use nix::fcntl::OFlag;
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

/// A failed create. `sandbox` holds what it made (its directory, and its
/// daemon once spawned), for the caller to stop and delete once.
#[derive(Debug)]
pub struct LocalCreateFailure {
    /// The create phase that failed.
    pub phase: LocalPhase,
    /// What the create made before it failed, for the caller to stop.
    pub sandbox: Option<Sandbox>,
    /// Why it failed.
    pub cause: RuntimeError,
}

impl Local {
    /// Makes the named environment's directory (0755) once: its commands'
    /// scratch folder `tmp` (1777), `daemon` (0755), where each of its
    /// daemons gets a folder of its own, and `workspaces`, a link to
    /// `mount_home` (#846), where every daemon of it mounts. No process is
    /// started. A failure after the directory was made returns it.
    pub fn create_environment(
        &self,
        labels: Vec<(String, String)>,
        mount_home: &Path,
    ) -> Result<Sandbox, Box<LocalCreateFailure>> {
        let fail = |phase, sandbox, cause| {
            Box::new(LocalCreateFailure {
                phase,
                sandbox,
                cause,
            })
        };
        let paths = self
            .paths()
            .map_err(|cause| fail(LocalPhase::Validate, None, cause))?;
        match fs::symlink_metadata(&paths.directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(fail(LocalPhase::Validate, None, error.into())),
            Ok(_) => {
                let cause = RuntimeError::Protocol("local Sandbox directory exists");
                return Err(fail(LocalPhase::Validate, None, cause));
            }
        }
        let id = crate::ContainerId::random()
            .map_err(|cause| fail(LocalPhase::Validate, None, cause))?;
        fs::DirBuilder::new()
            .mode(0o755)
            .create(&paths.directory)
            .map_err(|error| fail(LocalPhase::Create, None, error.into()))?;
        let mut sandbox = Sandbox::unstarted(id, paths.directory.clone(), labels);
        sandbox.environment = true;
        let made = (|| {
            fs::set_permissions(&paths.directory, Permissions::from_mode(0o755))?;
            fs::DirBuilder::new().mode(0o700).create(&paths.tmp)?;
            fs::set_permissions(&paths.tmp, Permissions::from_mode(0o1777))?;
            let daemons = paths.directory.join("daemon");
            fs::DirBuilder::new().mode(0o755).create(&daemons)?;
            fs::set_permissions(&daemons, Permissions::from_mode(0o755))?;
            std::os::unix::fs::symlink(mount_home, &paths.mounts)
        })();
        match made {
            Ok(()) => {
                #[cfg(target_os = "macos")]
                prestage_apfs_devices(&paths.directory, &self.environment);
                Ok(sandbox)
            }
            Err(error) => Err(fail(LocalPhase::Create, Some(sandbox), error.into())),
        }
    }

    /// Makes the named Sandbox's directory, writes `config` (the encoded
    /// daemon setup naming [`Self::paths`]) 0600, spawns `executable
    /// --config <setup>` in its own process group (Linux: its own session,
    /// `--new-session`) with no inherited
    /// environment but the search path, and waits up to `wait` for its
    /// listener line. Once anything is made, a failure returns it. A process
    /// daemon's start (macOS; on Linux the host environment's). A folder of
    /// that name no record named is reclaimed first (`orphan`).
    pub fn create(
        &self,
        executable: &Path,
        config: &[u8],
        wait: Duration,
        labels: Vec<(String, String)>,
    ) -> Result<Sandbox, Box<LocalCreateFailure>> {
        let fail = |phase, sandbox, cause| {
            Box::new(LocalCreateFailure {
                phase,
                sandbox,
                cause,
            })
        };
        let paths = self
            .paths()
            .map_err(|cause| fail(LocalPhase::Validate, None, cause))?;
        let checked = (|| {
            let metadata = fs::metadata(executable)?;
            if !executable.is_absolute() || !metadata.is_file() || metadata.len() == 0 {
                return Err(RuntimeError::Protocol("local daemon executable"));
            }
            if config.is_empty() || config.len() > 8192 || wait.is_zero() {
                return Err(RuntimeError::Protocol("local daemon setup/startup wait"));
            }
            match fs::symlink_metadata(&paths.directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
                // no record names it (a start killed before saving one):
                // its daemon is stopped and the folder removed
                Ok(_) => super::orphan::reclaim(&paths),
            }
        })();
        checked.map_err(|cause| fail(LocalPhase::Validate, None, cause))?;
        let id = crate::ContainerId::random()
            .map_err(|cause| fail(LocalPhase::Validate, None, cause))?;
        // one create of the directory: a name another start holds fails here
        fs::DirBuilder::new()
            .mode(0o755)
            .create(&paths.directory)
            .map_err(|error| fail(LocalPhase::Create, None, error.into()))?;
        let mut sandbox = Sandbox::unstarted(id, paths.directory.clone(), labels);
        let log = match prepare(&paths, config, self.mount_home.as_deref()) {
            Ok(log) => log,
            Err(error) => return Err(fail(LocalPhase::Create, Some(sandbox), error.into())),
        };
        let spawned = log.try_clone().and_then(|output| {
            let mut command = Command::new(executable);
            command
                .arg("--config")
                .arg(&paths.config)
                .env_clear()
                .env("PATH", host_search_path())
                .envs(self.environment.iter().map(|(k, v)| (k, v)))
                .current_dir(&paths.directory)
                .stdin(Stdio::null())
                .stdout(output)
                .stderr(log);
            // Linux (the host environment): a session of its own, which the
            // daemon makes itself (`setsid`, so never with a process group
            // set here), so closing the caller's terminal does not end it;
            // macOS: a process group of its own
            match cfg!(target_os = "linux") {
                true => command.arg(crate::spawn::NEW_SESSION),
                false => command.process_group(0),
            };
            command.spawn()
        });
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => return Err(fail(LocalPhase::Start, Some(sandbox), error.into())),
        };
        let process = match LocalProcess::observe(child.id()) {
            Ok(process) => process,
            Err(error) => {
                // spawned but unobservable: end it here, it has no identity to record
                let _ = child.kill();
                let _ = child.wait();
                return Err(fail(LocalPhase::Start, Some(sandbox), error.into()));
            }
        };
        // named in the folder at once, so a start killed before its record
        // is saved leaves the process identifiable (`orphan`)
        if let Err(error) = super::orphan::note(&paths.directory, &process) {
            sandbox.process = Some(process);
            return Err(fail(LocalPhase::Start, Some(sandbox), error.into()));
        }
        sandbox.process = Some(process);
        *sandbox
            .child
            .get_mut()
            .unwrap_or_else(|error| error.into_inner()) = Some(child);
        match listener::await_listener(&paths.log, wait, &|| {
            sandbox.reap();
            sandbox.process.is_some_and(LocalProcess::alive)
        }) {
            Ok(port) => {
                sandbox.port = port;
                Ok(sandbox)
            }
            Err(cause) => Err(fail(LocalPhase::Listener, Some(sandbox), cause)),
        }
    }
}

/// The setup and overlay directories (0700), the scratch directory (1777),
/// the setup file (0600, written once) and the empty log file (0600) it
/// returns. With a `mount_home` (#846), its `workspaces` is a link to it,
/// made once: the daemon makes that folder and mounts there, and a stop or
/// delete follows the link to every mount.
fn prepare(paths: &LocalPaths, config: &[u8], mount_home: Option<&Path>) -> io::Result<File> {
    // the process umask may narrow the create mode
    fs::set_permissions(&paths.directory, Permissions::from_mode(0o755))?;
    for file in [&paths.config, &paths.overlay] {
        let parent = file
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "local path"))?;
        fs::DirBuilder::new().mode(0o700).create(parent)?;
    }
    fs::DirBuilder::new().mode(0o700).create(&paths.tmp)?;
    fs::set_permissions(&paths.tmp, Permissions::from_mode(0o1777))?;
    if let Some(home) = mount_home {
        std::os::unix::fs::symlink(home, &paths.mounts)?;
    }
    let private = |path: &Path| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC).bits())
            .open(path)
    };
    private(&paths.config)?.write_all(config)?;
    private(&paths.log)
}

#[cfg(target_os = "macos")]
fn apfs_prestage_enabled(env_vars: &[(String, String)]) -> bool {
    let env_val = |key: &str| -> Option<String> {
        env_vars
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var(key).ok())
    };
    if env_val("LAYERFS_MACOS_ROUTE").is_some_and(|v| v.eq_ignore_ascii_case("nfs")) {
        return false;
    }
    for key in [
        "LAYERFS_NFS_MOUNT",
        "LAYERFS_NFS_UNMOUNT",
        "LAYERFS_NFS_FORCE",
        "LAYERFS_NFS_FLUSH",
    ] {
        if env_val(key).is_some_and(|v| !v.trim().is_empty()) {
            return false;
        }
    }
    Path::new("/sbin/newfs_apfs").is_file()
        && Path::new("/sbin/mount_apfs").is_file()
        && Path::new("/usr/bin/hdiutil").is_file()
}

#[cfg(target_os = "macos")]
fn prestage_apfs_devices(sandbox_dir: &Path, env_vars: &[(String, String)]) {
    if !apfs_prestage_enabled(env_vars) {
        return;
    }
    let Some(run_dir) = sandbox_dir
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "run"))
    else {
        return;
    };
    let Some(machine_dir) = run_dir.parent() else {
        return;
    };
    let cache_root = machine_dir.join("apfs-cache");
    let pre_dir = sandbox_dir.join("apfs-pre");
    let tpl_16k = cache_root.join("template-16k.raw");
    let _ = fs::remove_file(cache_root.join("template-16k.asif"));
    if !tpl_16k.is_file() && fs::DirBuilder::new().mode(0o755).create(&pre_dir).is_ok() {
        let _ = layerfs_os::process::ensure_apfs_template(
            &cache_root,
            &pre_dir,
            "template-16k.raw",
            "template-16k-raw.lock",
            16 * 1024 * 1024 * 1024,
            Some(16_384),
            Duration::from_secs(30),
        );
    }
    let tpl_16k = tpl_16k.is_file().then_some(tpl_16k);
    let root = recent_cached_root(&cache_root.join("roots"));
    if tpl_16k.is_none() && root.is_none() {
        let _ = fs::remove_dir(&pre_dir);
        return;
    }
    if !pre_dir.is_dir() && fs::DirBuilder::new().mode(0o755).create(&pre_dir).is_err() {
        return;
    }
    std::thread::scope(|scope| {
        let pre_ref = &pre_dir;
        // Clones `src` to `raw_name`, attaches it and records `<whole>\t<vol>`
        // (plus `\t<tag>`) in `<meta_stem>.meta` for the daemon to claim.
        let stage = |src: &Path, raw_name: &'static str, meta_stem: &'static str, tag: &str| {
            let src = src.to_path_buf();
            let tag = tag.to_owned();
            std::thread::Builder::new()
                .name(format!("layerfs-apfs-{meta_stem}"))
                .spawn_scoped(scope, move || {
                    let raw = pre_ref.join(raw_name);
                    if layerfs_os::process::clonefile(&src, &raw).is_err() {
                        return;
                    }
                    let Some(s) = raw.to_str() else {
                        let _ = fs::remove_file(&raw);
                        return;
                    };
                    match layerfs_os::process::di2_attach(s, None, true) {
                        Ok((whole, Some(vol))) => {
                            let tmp = pre_ref.join(format!("{meta_stem}.tmp"));
                            let dst = pre_ref.join(format!("{meta_stem}.meta"));
                            let line = if tag.is_empty() {
                                format!("{whole}\t{vol}\n")
                            } else {
                                // A volume that stayed mounted or changed must not
                                // be claimed; the daemon then ejects it.
                                if first_mount(&pre_ref.join(format!("{meta_stem}.mnt")), &vol) {
                                    format!("{whole}\t{vol}\t{tag}\n")
                                } else {
                                    let _ = layerfs_os::process::eject_disk(&whole);
                                    let _ = fs::remove_file(&raw);
                                    return;
                                }
                            };
                            if fs::write(&tmp, line).is_ok() && fs::rename(&tmp, &dst).is_ok() {
                                return;
                            }
                            let _ = fs::remove_file(&tmp);
                            let _ = layerfs_os::process::eject_disk(&whole);
                            let _ = fs::remove_file(&raw);
                        }
                        Ok((whole, None)) => {
                            let _ = layerfs_os::process::eject_disk(&whole);
                            let _ = fs::remove_file(&raw);
                        }
                        Err(_) => {
                            let _ = fs::remove_file(&raw);
                        }
                    }
                })
                .ok()
        };
        let mut handles = Vec::new();
        if let Some(tpl) = tpl_16k.as_deref() {
            handles.push(stage(tpl, "pool-1.raw", "pre-16k", ""));
            handles.push(stage(tpl, "ws-0.raw", "pre-tiny16k", ""));
        }
        if let Some((raw, hex)) = root.as_ref() {
            handles.push(stage(raw, "root.raw", "pre-root", hex));
        }
        for handle in handles.into_iter().flatten() {
            let _ = handle.join();
        }
    });
}

/// Mounts the attached volume `vol` once at `point` (empty, so union-first as
/// a Workspace mount) and unmounts it, so the daemon's claim skips the
/// first-mount work APFS does on a freshly attached device (about 30 ms).
/// `true`: the device may be claimed — mounted and unmounted with the same
/// volume stamp on both sides, or not mounted at all; `false`: the volume
/// stayed mounted or changed, so it must not be claimed.
#[cfg(target_os = "macos")]
fn first_mount(point: &Path, vol: &str) -> bool {
    use layerfs_os::process::{mount_apfs_volume, unmount_path, volume_mod_stamp};
    if fs::DirBuilder::new().mode(0o700).create(point).is_err() {
        return true;
    }
    if mount_apfs_volume(vol, point, true, false).is_err() {
        let _ = fs::remove_dir(point);
        return true;
    }
    let first = volume_mod_stamp(point).ok();
    let last = volume_mod_stamp(point).ok();
    let unmounted = unmount_path(point, false).is_ok() || unmount_path(point, true).is_ok();
    let _ = fs::remove_dir(point);
    unmounted && first.is_some() && first == last
}

/// The machine's most recently used cached APFSX root image (`<hex>.raw`
/// beside its `<hex>.manifest`, whose mtime each mount of it refreshes), if any.
#[cfg(target_os = "macos")]
fn recent_cached_root(roots: &Path) -> Option<(std::path::PathBuf, String)> {
    fs::read_dir(roots)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let hex = path
                .file_name()?
                .to_str()?
                .strip_suffix(".manifest")?
                .to_owned();
            let raw = roots.join(format!("{hex}.raw"));
            let used = entry.metadata().ok()?.modified().ok()?;
            raw.is_file().then_some((used, raw, hex))
        })
        .max_by_key(|(used, _, _)| *used)
        .map(|(_, raw, hex)| (raw, hex))
}
