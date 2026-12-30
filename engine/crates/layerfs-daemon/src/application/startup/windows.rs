//! Checked in-process entry for the Windows NFS executable.
use super::super::Application;
use layerfs_os::windows_store::Store;
use layerfs_protocol::{
    provision::daemon_setup::{DaemonSetup, IdleExit},
    DaemonStore, KernelRoute,
};
use std::{
    fs, io,
    net::{SocketAddr, TcpListener},
    os::windows::fs::MetadataExt,
    path::{Component, Path, Prefix},
};

/// The executable marker read by home.get. The same build script stamps Hello.
pub const BUILD_MARKER: &[u8] = concat!(
    "layerfs-build-identity:",
    env!("LAYERFS_DAEMON_BUILD_IDENTITY")
)
.as_bytes();

/// Maximum length of one private setup record, in bytes.
pub const SETUP_LIMIT: usize = 8192;

/// Validate the complete record before binding a socket or acquiring an
/// overlay. Report the control address once after startup and serve it here.
/// Keep both the listener and the Application private so no caller can supply
/// a different address, skip admission or start a second serving loop.
pub fn serve(
    record: &[u8],
    ready: impl FnOnce(SocketAddr) -> io::Result<()>,
) -> Result<(), &'static str> {
    if record.len() > SETUP_LIMIT {
        return Err("setup record size");
    }
    let setup = DaemonSetup::decode(record).map_err(|_| "setup fields")?;
    let Checked { store, idle } = check(&setup)?;
    let listener = TcpListener::bind(&setup.listen).map_err(|_| "control bind")?;
    let addr = listener.local_addr().map_err(|_| "control address")?;
    let application =
        Application::start(setup).map_err(|_| "startup failed, retain overlay directory")?;
    // An opened SQLite session now owns its own directory and file pins.
    drop(store);
    if let Some((idle, handle)) = idle {
        // Only one foreground service per Windows process. Even an error
        // ending the watcher or listener must not release this read handle
        // while a worker could still reach the Store. As with process::exit,
        // the kernel closes it on process teardown, including a forced exit.
        static SESSION: std::sync::OnceLock<fs::File> = std::sync::OnceLock::new();
        SESSION.set(handle).map_err(|_| "session already started")?;
        super::idle::watch(&application, idle).map_err(|_| "idle watcher")?;
    }
    ready(addr).map_err(|_| "startup reply")?;
    application
        .serve(listener)
        .map_err(|_| "serve failed, retain overlay directory")
}

struct Checked {
    store: Option<Store>,
    idle: Option<(IdleExit, fs::File)>,
}

fn check(setup: &DaemonSetup) -> Result<Checked, &'static str> {
    if setup.listen != "127.0.0.1:0"
        || setup.route != KernelRoute::Nfs
        || !setup.store.opens_existing()
        || setup.limits.serial_low_water >= layerfs_vfs::SERIAL_REFILL
    {
        return Err("expected loopback NFS and an existing Store");
    }
    // The launcher must supply a new directory on private local disk,
    // accessible only to its user and SYSTEM. No mount home is acquired.
    let overlay = Path::new(&setup.overlay);
    let dir = overlay.parent().ok_or("overlay directory")?;
    let mounts = Path::new(&setup.mounts);
    if !matches!(overlay.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
        || dir.parent().is_none()
        || overlay.file_name() != Some(std::ffi::OsStr::new("template.sqlite"))
        || !matches!(mounts.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
        || mounts.parent().is_none()
        || dir.starts_with(mounts)
        || mounts.starts_with(dir)
    {
        return Err("separate local overlay directory");
    }
    for parent in dir.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let attrs = fs::symlink_metadata(parent).map_err(|_| "overlay directory metadata")?;
        if !attrs.is_dir() || attrs.file_attributes() & 0x400 != 0 {
            return Err("redirected overlay directory");
        }
    }
    if !separate(dir, mounts).map_err(|_| "separate local overlay directory")? {
        return Err("separate local overlay directory");
    }
    if fs::read_dir(dir)
        .map_err(|_| "overlay directory access")?
        .next()
        .is_some()
    {
        return Err("expected a fresh overlay directory");
    }
    let idle = if let Some(idle) = &setup.idle_exit {
        if !matches!(setup.store, DaemonStore::Sqlite { .. })
            || idle.after_ms != 1000
            || idle.guard != format!("{}.guard", dir.to_str().ok_or("runtime directory")?)
        {
            return Err("expected local SDK session guard");
        }
        let handle = super::idle::windows_guard(&idle.guard, 3)
            .map_err(|_| "unverified SDK session guard")?;
        Some((idle.clone(), handle))
    } else {
        None
    };
    match &setup.store {
        DaemonStore::Postgres { .. } => Ok(Checked { store: None, idle }),
        DaemonStore::Sqlite {
            locator,
            install: Some(manifest),
        } if manifest.daemon_sqlite.is_some() => {
            // Decode already matched the locator and explicit Normal profile.
            // Never take a writer lock across the shared bootstrap.
            let path = Path::new(locator);
            let store = Store::open(path).map_err(|_| "private local NTFS Store")?;
            let parent = path.parent().ok_or("Store directory")?;
            for other in [dir, mounts] {
                if !separate(parent, other).map_err(|_| "separate Store directory")? {
                    return Err("separate Store directory");
                }
            }
            store.sidecars().map_err(|_| "NTFS Store sidecars")?;
            Ok(Checked {
                store: Some(store),
                idle,
            })
        }
        DaemonStore::Sqlite { .. } => Err("expected an installed SQLite Store"),
    }
}

/// Windows accepts case aliases and short names. Resolve only existing
/// directories, from the drive root down, refusing reparse points before
/// following them. A missing component cannot contain the existing overlay.
/// The launcher keeps both paths private throughout startup.
fn separate(dir: &Path, mounts: &Path) -> io::Result<bool> {
    let overlay = fs::canonicalize(dir)?;
    for parent in mounts.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let metadata = match fs::symlink_metadata(parent) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        };
        if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
            return Ok(false);
        }
        let here = fs::canonicalize(parent)?;
        if overlay == here || (parent == mounts && overlay.starts_with(here)) {
            return Ok(false);
        }
    }
    Ok(true)
}
