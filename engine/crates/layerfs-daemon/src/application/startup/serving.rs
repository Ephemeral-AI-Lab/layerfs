//! Kernel serving assembly over the daemon's one Store and one overlay owner.
use crate::{
    store::Store,
    workspace::{ExportServing, ExportServingConfig, Helper, KernelServing, Mounter, Service},
    Owner,
};
use layerfs_protocol::provision::daemon_setup::DaemonSetup;
use layerfs_protocol::KernelRoute;
use std::{path::Path, sync::Arc};

/// Optional helper command lines (`{port}`, `{export}`, `{dir}` replaced)
/// overriding the host client's defaults for the NFS route. A mount line must
/// mount `127.0.0.1:{export}`: the export refuses every other path.
pub const NFS_MOUNT: &str = "LAYERFS_NFS_MOUNT";
pub const NFS_UNMOUNT: &str = "LAYERFS_NFS_UNMOUNT";
pub const NFS_FORCE: &str = "LAYERFS_NFS_FORCE";
pub const NFS_FLUSH: &str = "LAYERFS_NFS_FLUSH";
/// The NFS companions' scratch folder in the daemon's own directory.
pub const SPILL: &str = "appledouble";

/// Whether this daemon serves its mounts over NFS. The setup chooses the
/// route; macOS has no other route: there `check_route` accepts only NFS.
pub(super) fn nfs_route(setup: &DaemonSetup) -> bool {
    cfg!(target_os = "macos") || setup.route == KernelRoute::Nfs
}

/// The provider's route choice, asserted before anything is served: `fuse`,
/// `fuse-user` or `nfs`, and only `nfs` on macOS.
pub(super) fn check_route(route: KernelRoute) -> std::io::Result<()> {
    match route {
        KernelRoute::Nfs => Ok(()),
        KernelRoute::Fuse | KernelRoute::FuseUser if !cfg!(target_os = "macos") => Ok(()),
        KernelRoute::Fuse | KernelRoute::FuseUser => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "kernel route {} is not served on macOS; only nfs",
                route.as_str()
            ),
        )),
    }
}
/// Whether this daemon mounts for an ordinary user through `fusermount3`
/// and its commands share its identity (host mode on Linux).
pub(super) fn user_route(setup: &DaemonSetup) -> bool {
    setup.route == KernelRoute::FuseUser
}
/// This program as the helper that flushes one volume (`cli::FLUSH_VOLUME`):
/// a child can be ended at the helpers' deadline, a call of this process
/// cannot. `sync(2)`, the flush elsewhere, runs in this process.
fn write_back() -> Option<Helper> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let program = std::env::current_exe().ok()?.into_os_string();
    let words = [
        program.into_string().ok()?,
        super::cli::FLUSH_VOLUME.into(),
        "{dir}".into(),
    ];
    Some(Helper(words.into()))
}
/// NFS serving for the native route, from the protected setup and the
/// declared helper overrides. Nothing is mounted until an explicit Attach.
pub(super) fn assemble_export(setup: &DaemonSetup) -> std::io::Result<Option<Arc<ExportServing>>> {
    // The Windows control route owns a direct endpoint per binding.
    // Never start the Unix helpers, acquire a mount home or reclaim it.
    if cfg!(windows) || !nfs_route(setup) {
        return Ok(None);
    }
    let mounts = Path::new(&setup.mounts);
    if !mounts.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "mount home must be absolute",
        ));
    }
    if !mounts.is_dir() {
        std::fs::create_dir(mounts)?;
    }
    let mut mounter = Mounter::host();
    let helper = |name: &str| {
        std::env::var(name)
            .ok()
            .and_then(|line| Helper::words(&line))
    };
    if let Some(mount) = helper(NFS_MOUNT) {
        mounter.mount = mount;
    }
    if let Some(unmount) = helper(NFS_UNMOUNT) {
        mounter.unmount = unmount;
    }
    if let Some(force) = helper(NFS_FORCE) {
        mounter.force = force;
    }
    mounter.flush = helper(NFS_FLUSH);
    let mut config = ExportServingConfig::new(
        mounts.to_owned(),
        setup.command_uid,
        setup.command_gid,
        mounter,
    );
    config.write_back = write_back();
    // The companions' scratch lives in the daemon's own directory, which
    // holds the Overlay's, beside `fusectl` on the FUSE route (D5): the
    // mount home may be shared with other daemons.
    let own = Path::new(&setup.overlay).parent().and_then(Path::parent);
    config.spill_root = own
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Overlay parent"))?
        .join(SPILL);
    let serving = ExportServing::start(config);
    // Only this daemon's own leftovers go; another daemon's mounts under a
    // shared mount home are never touched.
    for line in serving.reclaim() {
        eprintln!("LAYERFS_NFS_RECLAIM {line}");
    }
    Ok(Some(Arc::new(serving)))
}

/// Control and kernel serving share the same Store handle and overlay owner;
/// the Service's registry stays the sole authority for every mount. The
/// Store takes its explicit serial low-water here, before any Workspace, and
/// its merge spill folder: the overlay template's folder, on the Sandbox's
/// own disk (never the Store, never the Sandbox's tmpfs). That folder
/// outlives the daemon, so the names a killed daemon's spills left there are
/// swept here, before any merge. Every daemon path (a Store opened at
/// startup, installed, or kept after a late install failure) builds its
/// Service here, so none merges without the folder. A pause of the Store's
/// read-aheads is noted in `quiet` as a Commit is, so the heap is trimmed.
pub fn service(
    store: Arc<Store>,
    owner: &Owner,
    kernel: Option<&Arc<KernelServing>>,
    export: Option<&Arc<ExportServing>>,
    serial_low_water: u64,
    overlay: &str,
    quiet: &Arc<layerfs_os::process::heap::Quiet>,
) -> Arc<Service> {
    let quiet = quiet.clone();
    store.on_read_pause(move || quiet.note());
    store.set_serial_low_water(serial_low_water);
    if let Some(folder) = std::path::Path::new(overlay).parent() {
        let scratch = layerfs_persistence::MergeScratch::local(folder.to_path_buf());
        // Windows starts in a fresh folder. Files retained by any
        // previous process must stay in their owner's custody.
        #[cfg(not(windows))]
        scratch.sweep();
        store.set_merge_scratch(scratch);
    }
    Arc::new(match (export, kernel) {
        (Some(export), _) => Service::with_export(store, owner, export.clone()),
        (None, Some(kernel)) => Service::with_kernel(store, owner, kernel.clone()),
        (None, None) => Service::new(store, owner),
    })
}
/// Kernel serving is a Linux capability; elsewhere control alone is assembled.
#[cfg(not(target_os = "linux"))]
pub(super) fn assemble(_setup: &DaemonSetup) -> std::io::Result<Option<Arc<KernelServing>>> {
    Ok(None)
}
#[cfg(target_os = "linux")]
pub(super) use linux::assemble;
#[cfg(target_os = "linux")]
mod linux {
    use crate::workspace::{KernelConfig, KernelServing};
    use layerfs_protocol::provision::daemon_setup::DaemonSetup;
    use nix::{
        fcntl::OFlag,
        unistd::{Gid, Uid},
    };
    use std::{
        fs::{self, OpenOptions, Permissions},
        io::{self, Write},
        os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        path::Path,
        sync::Arc,
        time::Duration,
    };

    /// Observation deadline for one Attach's all-loop serving evidence.
    const READY_WAIT: Duration = Duration::from_secs(5);
    /// Observation deadline for one unmount's loop joins and request drain.
    /// Expiry keeps the exact owners Retained; it cancels and drops nothing.
    const DRAIN_WAIT: Duration = Duration::from_secs(5);

    /// Assembles kernel serving once, before control readiness. No thread
    /// starts, no device is opened, and no Workspace is mounted until an
    /// explicit Attach.
    pub(in crate::application) fn assemble(
        setup: &DaemonSetup,
    ) -> io::Result<Option<Arc<KernelServing>>> {
        // The NFS route opens no FUSE device.
        if super::nfs_route(setup) {
            return Ok(None);
        }
        let mounts = Path::new(&setup.mounts);
        // The helper opens the device for an ordinary user; the daemon never
        // does, and its commands share its identity.
        let user = super::user_route(setup);
        if !user {
            device()?;
        }
        home(mounts, !user)?;
        // In the daemon's own directory, which holds the Overlay's (in a
        // Sandbox `/layerfs/daemon`, root's 0700), so no command identity
        // can reach another connection.
        // Best effort: where the mount is refused (a user namespace refuses
        // it, though not FUSE mounts) the shared tree, unmounted there, binds
        // nothing and forced unmount is refused before any effect, as it was
        // before this mount existed. The refusal is written once to stderr.
        let own = Path::new(&setup.overlay).parent().and_then(Path::parent);
        let private = own.ok_or_else(|| invalid("Overlay parent"))?;
        let control = match layerfs_fuse::mount::control_root(&private.join("fusectl")) {
            Ok(control) => control,
            Err(cause) => {
                let _ = writeln!(io::stderr().lock(), "LAYERFS_DAEMON_ABORT_UNBOUND {cause}");
                layerfs_fuse::mount::CONTROL.into()
            }
        };
        KernelServing::start(KernelConfig {
            mounts: mounts.to_owned(),
            owner_uid: Uid::effective().as_raw(),
            owner_gid: Gid::effective().as_raw(),
            command_uid: setup.command_uid,
            command_gid: setup.command_gid,
            ready_wait: READY_WAIT,
            drain_wait: DRAIN_WAIT,
            control,
            mounting: if user {
                layerfs_fuse::mount::Mounting::User
            } else {
                layerfs_fuse::mount::Mounting::Direct
            },
        })
        .map(|serving| Some(Arc::new(serving)))
        .map_err(|failure| io::Error::other(failure.to_string()))
    }
    /// The command identity must never open the FUSE device. The deployment
    /// supplies the daemon's own device node (a namespaces Sandbox makes one,
    /// already 0600); one attempt narrows it to its owner before control
    /// readiness. A node the daemon does not own, or one
    /// that stays reachable, refuses startup rather than serving unprotected.
    fn device() -> io::Result<()> {
        let path = Path::new("/dev/fuse");
        let protected = |metadata: &fs::Metadata| {
            metadata.file_type().is_char_device() && metadata.uid() == Uid::effective().as_raw()
        };
        let metadata = fs::symlink_metadata(path)?;
        if !protected(&metadata) {
            return Err(invalid("FUSE device ownership/type"));
        }
        if metadata.mode() & 0o077 != 0 {
            fs::set_permissions(path, Permissions::from_mode(0o600))?;
            let narrowed = fs::symlink_metadata(path)?;
            if !protected(&narrowed) || narrowed.mode() & 0o077 != 0 {
                return Err(invalid("FUSE device remains reachable"));
            }
        }
        Ok(())
    }
    /// The mount home is daemon-owned, writable by the daemon alone and,
    /// when commands run as another identity (`shared`), traversable by it.
    /// One create attempt; an existing path is checked, never repaired.
    fn home(path: &Path, shared: bool) -> io::Result<()> {
        if !path.is_absolute() {
            return Err(invalid("mount home must be absolute"));
        }
        match fs::symlink_metadata(path) {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new().mode(0o755).create(path)?;
                // The protected process umask narrows the create mode.
                fs::set_permissions(path, Permissions::from_mode(0o755))?;
            }
            Err(error) => return Err(error),
        }
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC).bits())
            .open(path)?;
        let metadata = directory.metadata()?;
        if !metadata.is_dir()
            || metadata.uid() != Uid::effective().as_raw()
            || metadata.mode() & 0o022 != 0
            || (shared && metadata.mode() & 0o005 != 0o005)
        {
            return Err(invalid("mount home ownership/mode/type"));
        }
        Ok(())
    }
    fn invalid(message: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, message)
    }
}
