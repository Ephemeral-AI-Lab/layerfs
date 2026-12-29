//! The Sandbox's root: the unpacked image (a read-only lower layer) with the
//! Sandbox's own empty writable layer on top, so every command sees the image
//! as `/` and everything it writes belongs to that Sandbox alone. Over it,
//! under `/layerfs`: `daemon`, the Sandbox's own directory, for root alone;
//! each of the spec's binds at its guest path (a sqlite Store's directory at
//! `/layerfs/daemon/store`); `home`, the Sandbox directory's `tmp`, its
//! commands' `HOME`; `tools`, its copy of the bundle's runtime layer, when
//! the spec names one, read-only, nosuid and nodev (R5); and a tmpfs at
//! `workspaces`, where the daemon mounts its Workspaces by name (#846). A
//! private `/proc`, `/dev` and `/tmp` are mounted over the image's own. This
//! host's `/etc/resolv.conf` and `/etc/hosts` are bound read-only over the
//! image's, so the daemon, on this host's network, resolves names exactly as
//! this host does. Commands get a mount view of their own (`commands_view`):
//! a slave copy of the daemon's, so every mount the daemon makes or removes
//! later (a Workspace) reaches them, with an empty folder over
//! `/layerfs/daemon` and, where this host's resolver is one the Sandbox's
//! own network cannot reach (a loopback or IPv6 one), the file the launcher
//! wrote (the spec's `resolver`) bound at `/etc/resolv.conf` in it alone.
//! Nothing the Sandbox mounts reaches the VM's mount tree: the init stage made
//! this mount namespace private first.
use layerfs_sandbox::{HelperSpec, SANDBOX_DAEMON, SANDBOX_HOME, SANDBOX_MOUNTS};
use nix::{
    mount::{mount, umount2, MntFlags, MsFlags},
    unistd::chdir,
};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// The devices ordinary commands need, bound from this host's `/dev`; beside
/// them only the daemon's FUSE device ([`fuse`]) is visible.
const DEVICES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];

/// Builds the Sandbox's root at `spec.root`: the image as the overlay's lower
/// layer, the Sandbox's own `upper` and `work` above it, and the private mounts
/// that must not come from the image.
pub(super) fn build(spec: &HelperSpec) -> Result<(), String> {
    fs::set_permissions(&spec.root, fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("{}: {error}", spec.root.display()))?;
    overlay(spec)?;
    // an overlay's own root takes its attributes from the empty upper
    // directory, which is root's 0700 on this host: the root a command sees
    // must instead be one it can traverse, as a container's `/` is
    fs::set_permissions(&spec.root, fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("{}: {error}", spec.root.display()))?;
    let proc_directory = inside(&spec.root, Path::new("/proc"))?;
    mount(
        None::<&Path>,
        &proc_directory,
        Some("proc"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        None::<&str>,
    )
    .map_err(|error| format!("mounting {}: {error}", proc_directory.display()))?;
    devices(&inside(&spec.root, Path::new("/dev"))?)?;
    let scratch = inside(&spec.root, Path::new("/tmp"))?;
    tmpfs(
        &scratch,
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        "mode=1777",
    )?;
    // the daemon's program, setup, overlay databases and log
    bind(&spec.sandbox, &place(&spec.root, SANDBOX_DAEMON)?, false)?;
    // the spec's binds: a sqlite Store's directory, where SQLite's WAL and
    // the writers' directory lock see the same inode as every other opener
    // on this kernel; none for a PostgreSQL Store
    for entry in &spec.binds {
        bind(
            &entry.host,
            &inside(&spec.root, &entry.guest)?,
            !entry.read_write,
        )?;
    }
    // commands' home
    bind(
        &spec.sandbox.join("tmp"),
        &place(&spec.root, SANDBOX_HOME)?,
        false,
    )?;
    if let Some(runtime) = &spec.runtime {
        bind_runtime(runtime, &spec.root)?;
    }
    // the daemon's Workspace mount home (#846), its own tmpfs
    let workspaces = place(&spec.root, SANDBOX_MOUNTS)?;
    tmpfs(&workspaces, MsFlags::MS_NODEV, "mode=0755")?;
    resolver(spec)
}

/// This host's [`RESOLVER_FILES`], each bound read-only at its own path in
/// the root, over the image's file: the daemon's view, as this host
/// resolves. A mount point the image lacks (its copy
/// leaves both files out) is made empty, 0644, in the Sandbox's own
/// writable layer, and one that is a link or another non-file is replaced
/// there. An image whose `/etc` is not a plain directory keeps its own
/// files (a bind through a link would leave the root before the pivot); so
/// does one whose entry is a directory. A file this host lacks is not bound.
///
/// [`RESOLVER_FILES`]: layerfs_sandbox::RESOLVER_FILES
fn resolver(spec: &HelperSpec) -> Result<(), String> {
    let targets = spec.resolver_targets()?;
    let etc = spec.root.join("etc");
    match fs::symlink_metadata(&etc) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => directory(&etc, 0o755)?,
        Err(error) => return Err(format!("{}: {error}", etc.display())),
    }
    for guest in targets {
        let source = guest.clone();
        if !fs::metadata(&source).is_ok_and(|metadata| metadata.is_file()) {
            continue;
        }
        let target = inside_file(&spec.root, &guest);
        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(metadata) if metadata.is_dir() => continue,
            Ok(_) => {
                fs::remove_file(&target)
                    .map_err(|error| format!("{}: {error}", target.display()))?;
                empty_file(&target)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => empty_file(&target)?,
            Err(error) => return Err(format!("{}: {error}", target.display())),
        }
        bind(&source, &target, true)?;
    }
    Ok(())
}

/// The resolver file's place, which a written one replaces in the
/// commands' view.
const RESOLV_CONF: &str = "/etc/resolv.conf";

/// Makes the pivoted root's mounts shared within the Sandbox's mount
/// namespace, which is private to the VM's: the commands' view
/// (`commands_view`), a slave copy, then receives every mount and unmount
/// the daemon makes here, and nothing made there comes back.
pub(super) fn share() -> Result<(), String> {
    mount(
        None::<&Path>,
        Path::new("/"),
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_SHARED,
        None::<&str>,
    )
    .map_err(|error| format!("sharing the Sandbox's mounts with its commands' view: {error}"))
}

/// In a new mount namespace made from the daemon's pivoted one (shared by
/// `share`): every mount made a slave of the daemon's; then `written`, the
/// resolver file the launcher wrote for the Sandbox's own network, if any,
/// bound read-only at `/etc/resolv.conf` where the daemon's view has a file
/// there (an image whose `/etc` or `/etc/resolv.conf` is not one keeps its
/// own, as `resolver` left it); then an empty read-only folder, root's 0700,
/// over [`SANDBOX_DAEMON`], so commands see nothing of the daemon's. The
/// caller is the process commands join.
pub(super) fn commands_view(written: Option<&Path>) -> Result<(), String> {
    nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNS)
        .map_err(|error| format!("creating the commands' mount view: {error}"))?;
    mount(
        None::<&Path>,
        Path::new("/"),
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_SLAVE,
        None::<&str>,
    )
    .map_err(|error| format!("making the commands' mount view a slave: {error}"))?;
    let etc = fs::symlink_metadata("/etc").is_ok_and(|metadata| metadata.is_dir());
    let file = fs::symlink_metadata(RESOLV_CONF).is_ok_and(|metadata| metadata.is_file());
    if let Some(written) = written.filter(|_| etc && file) {
        bind(written, Path::new(RESOLV_CONF), true)?;
    }
    // last: the written file is one of the covered directory's
    tmpfs(
        Path::new(SANDBOX_DAEMON),
        MsFlags::MS_NODEV | MsFlags::MS_NOEXEC | MsFlags::MS_RDONLY,
        "mode=0700",
    )
}

/// `path`'s place inside `root`, not made: `/a/b` becomes `<root>/a/b`.
fn inside_file(root: &Path, path: &Path) -> PathBuf {
    root.join(path.strip_prefix("/").unwrap_or(path))
}

/// An empty 0644 file at `path`, a bind's mount point.
fn empty_file(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path)
        .map(drop)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// `guest`'s place inside `root`, made in the Sandbox's own writable layer;
/// an image where a part of it is not a plain directory (a link would lead
/// a mount out of the root before the pivot) is refused.
fn place(root: &Path, guest: &str) -> Result<PathBuf, String> {
    let mut at = root.to_owned();
    for part in guest.split('/').filter(|part| !part.is_empty()) {
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "the image's {} is not a directory, so the Sandbox's {guest} cannot be mounted",
                    at.display()
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => directory(&at, 0o755)?,
            Err(error) => return Err(format!("{}: {error}", at.display())),
        }
    }
    Ok(at)
}

/// The runtime layer at `source`, bound read-only, nosuid and nodev at
/// [`RUNTIME`] inside `root`.
fn bind_runtime(source: &Path, root: &Path) -> Result<(), String> {
    let at = place(root, RUNTIME)?;
    let flags = MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
    mount(
        Some(source),
        &at,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .map_err(|error| format!("binding {} at {}: {error}", source.display(), at.display()))?;
    mount(
        None::<&Path>,
        &at,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY | flags,
        None::<&str>,
    )
    .map_err(|error| format!("making {} read-only: {error}", at.display()))
}

/// Where the runtime layer is bound inside the root.
const RUNTIME: &str = layerfs_sandbox::backend::namespaces::linux::runtime::GUEST;

/// The image as the root's lower layer and the Sandbox's own upper and work
/// directories above it. The result is one mount, so a command's writes stay
/// in the upper directory and the image is never modified.
fn overlay(spec: &HelperSpec) -> Result<(), String> {
    let data = format!(
        "lowerdir={},upperdir={},workdir={}",
        spec.lower.display(),
        spec.upper.display(),
        spec.work.display()
    );
    mount(
        Some("overlay"),
        &spec.root,
        Some("overlay"),
        MsFlags::MS_NOSUID,
        Some(data.as_str()),
    )
    .map_err(|error| {
        format!(
            "mounting the image {} over {} with {}: {error}",
            spec.lower.display(),
            spec.root.display(),
            data
        )
    })
}

/// Pivots to `root`, so the VM's own tree is no longer reachable from the
/// Sandbox, and drops the old root.
pub(super) fn pivot(root: &Path) -> Result<(), String> {
    // the private root must be a mount point of its own, which the overlay is
    chdir(root).map_err(|error| format!("{}: {error}", root.display()))?;
    nix::unistd::pivot_root(Path::new("."), Path::new("."))
        .map_err(|error| format!("pivoting to the Sandbox's root: {error}"))?;
    umount2(Path::new("."), MntFlags::MNT_DETACH)
        .map_err(|error| format!("dropping the VM's root: {error}"))?;
    chdir("/").map_err(|error| format!("entering the Sandbox's root: {error}"))
}

/// The FUSE device, for root alone. A node of the Sandbox's own, not a bind
/// of this host's: the daemon narrows the mode of the one it has, and through
/// a bind that would shut the host's other users out of FUSE.
fn fuse(dev: &Path) -> Result<(), String> {
    use nix::sys::stat::{mknod, Mode, SFlag};
    use std::os::unix::fs::MetadataExt;
    let host = fs::metadata("/dev/fuse").map_err(|error| format!("/dev/fuse: {error}"))?;
    let own = dev.join("fuse");
    mknod(
        &own,
        SFlag::S_IFCHR,
        Mode::S_IRUSR | Mode::S_IWUSR,
        host.rdev(),
    )
    .map_err(|error| format!("making {}: {error}", own.display()))
}

/// A private `/dev`: the FUSE device, the basic ones, a `devpts` of its own for pseudo
/// terminals, and a `shm` directory for what expects one.
fn devices(dev: &Path) -> Result<(), String> {
    tmpfs(dev, MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC, "mode=0755")?;
    fuse(dev)?;
    let host = Path::new("/dev");
    for name in DEVICES {
        let source = host.join(name);
        if fs::symlink_metadata(&source).is_err() {
            continue;
        }
        // a bind needs its target to exist; the device then replaces this
        // placeholder in the private tmpfs
        let target = dev.join(name);
        fs::write(&target, b"").map_err(|error| format!("{}: {error}", target.display()))?;
        bind(&source, &target, false)?;
    }
    let pts = dev.join("pts");
    directory(&pts, 0o755)?;
    mount(
        None::<&Path>,
        &pts,
        Some("devpts"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620"),
    )
    .map_err(|error| format!("mounting {}: {error}", pts.display()))?;
    let shm = dev.join("shm");
    directory(&shm, 0o755)?;
    tmpfs(&shm, MsFlags::MS_NOSUID | MsFlags::MS_NODEV, "mode=1777")?;
    for (name, target) in [
        ("ptmx", "pts/ptmx"),
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        let link = dev.join(name);
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(target, &link)
            .map_err(|error| format!("{}: {error}", link.display()))?;
    }
    Ok(())
}

/// `path`'s place inside `root`, made: `/a/b` becomes `<root>/a/b`.
fn inside(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let relative = path
        .strip_prefix("/")
        .map_err(|_| format!("{} is not an absolute runtime path", path.display()))?;
    let target = root.join(relative);
    fs::create_dir_all(&target).map_err(|error| format!("{}: {error}", target.display()))?;
    Ok(target)
}

/// A tmpfs at `target`, so nothing it holds outlives the namespaces.
fn tmpfs(target: &Path, flags: MsFlags, data: &str) -> Result<(), String> {
    mount(
        Some("tmpfs"),
        target,
        Some("tmpfs"),
        flags | MsFlags::MS_NOSUID,
        Some(data),
    )
    .map_err(|error| format!("mounting a tmpfs at {}: {error}", target.display()))
}

/// `source` at `target`, read-only when `read_only`.
fn bind(source: &Path, target: &Path, read_only: bool) -> Result<(), String> {
    mount(
        Some(source),
        target,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .map_err(|error| {
        format!(
            "binding {} at {}: {error}",
            source.display(),
            target.display()
        )
    })?;
    if !read_only {
        return Ok(());
    }
    mount(
        None::<&Path>,
        target,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
        None::<&str>,
    )
    .map_err(|error| format!("making {} read-only: {error}", target.display()))
}

fn directory(path: &Path, mode: u32) -> Result<(), String> {
    if let Err(error) = fs::DirBuilder::new().mode(mode).create(path) {
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(format!("{}: {error}", path.display()));
        }
    }
    Ok(())
}
