//! The clear stage (records layout 4): the Workspace mounts a dead daemon
//! left in a running Sandbox. Its FUSE connections died with it, so each
//! mount answers `ENOTCONN` to every command until it is detached, and
//! nothing outside the Sandbox's mount namespace can reach it. A killed
//! daemon can also still be there: a thread of it waits in the kernel for a
//! reply only the daemon could give, so its connection never ends by itself
//! ([`force_off`]). The helper checks that the inner init stage `--inner`
//! names (`<pid>:<start time>`) is still that process, enters its mount
//! namespace and forces each point off, then removes its now empty folder.
//! The commands' own mount view is a slave of that namespace, so the detach
//! reaches it too. Only points under the Sandbox's Workspace
//! mount home (`SANDBOX_MOUNTS`) are touched; a point that is no longer a
//! mount, or no longer there, is already clear. Nothing is retried.
use nix::{
    errno::Errno,
    mount::{umount2, MntFlags},
    sched::{setns, CloneFlags},
};
use std::{
    ffi::OsString,
    fs::File,
    path::{Component, Path, PathBuf},
};

/// Where a namespaces Sandbox's daemons mount its Workspaces.
const WORKSPACES: &str = layerfs_sandbox::SANDBOX_MOUNTS;

/// Clears every point and exits 0, or fails naming the first it could not
/// clear (the later ones are still tried).
pub(super) fn run(arguments: &[OsString]) -> Result<i32, String> {
    let (inner, points) = parse(arguments)?;
    let pid = super::daemon::inner_stage(inner)?;
    let mount = File::open(format!("/proc/{pid}/ns/mnt"))
        .map_err(|error| format!("opening the Sandbox's mnt namespace: {error}"))?;
    setns(mount, CloneFlags::CLONE_NEWNS)
        .map_err(|error| format!("entering the Sandbox's mount namespace: {error}"))?;
    let mut failed = None;
    for point in &points {
        match force_off(point) {
            Ok(()) => {
                let _ = std::fs::remove_dir(point);
            }
            // not a mount (any more), or not there: already clear
            Err(Errno::EINVAL | Errno::ENOENT) => {}
            Err(error) => {
                failed.get_or_insert(format!("detaching {}: {error}", point.display()));
            }
        }
    }
    match failed {
        None => Ok(0),
        Some(error) => Err(error),
    }
}

/// Ends the FUSE connection behind mount point `point` and detaches it
/// lazily, in one call: the kernel fails every request of the connection
/// still waiting for a reply (`MNT_FORCE`), so whatever waits for one goes
/// on, a killed daemon's own threads included. A point that is a symbolic
/// link is never followed.
pub(super) fn force_off(point: &Path) -> Result<(), Errno> {
    umount2(
        point,
        MntFlags::MNT_FORCE | MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW,
    )
}

/// `--inner <pid>:<start> <point>...`: each point an absolute path under
/// [`WORKSPACES`] with no `.` or `..` part.
fn parse(arguments: &[OsString]) -> Result<((u32, u64), Vec<PathBuf>), String> {
    let usage = || super::USAGE.to_owned();
    let [flag, inner, points @ ..] = arguments else {
        return Err(usage());
    };
    if flag != "--inner" {
        return Err(usage());
    }
    let inner = super::daemon::inner_of(inner).ok_or_else(usage)?;
    let points = (points.iter())
        .map(|point| {
            let path = PathBuf::from(point);
            let plain =
                (path.components()).all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
            match plain && path.starts_with(WORKSPACES) && path != Path::new(WORKSPACES) {
                true => Ok(path),
                false => Err(format!(
                    "{} is not a Workspace mount of the Sandbox (under {WORKSPACES})",
                    path.display()
                )),
            }
        })
        .collect::<Result<_, _>>()?;
    Ok((inner, points))
}
