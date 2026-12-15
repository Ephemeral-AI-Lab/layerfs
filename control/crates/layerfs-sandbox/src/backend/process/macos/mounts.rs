//! Kernel mounts left under a process Sandbox's directory once its daemon is
//! gone. A container's mounts end with its namespace; this daemon's stay in
//! the one kernel ("transport endpoint is not connected") until detached. The
//! table is `mount`'s output and a mount is forced off with `umount -f`.
use std::{
    io,
    path::{Path, PathBuf},
};

/// Mount points at or under `directory`, deepest first, from this
/// process's mount table. The table names real paths (`/private/var/...`
/// for `/var/...`), so the directory's real path is matched too.
///
/// A Sandbox directory whose `workspaces` is a link (#846: its daemon mounts
/// in the home's `sandbox/<name>/workspaces`) has its mounts under the
/// link's target too, which are listed with it.
pub(crate) fn under(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut places = vec![directory.to_owned()];
    places.extend(directory.canonicalize().ok());
    if let Some(home) = linked_home(directory) {
        places.extend(home.canonicalize().ok());
        places.push(home);
    }
    let mut found: Vec<PathBuf> = (super::mount_points()?.into_iter())
        .filter(|point| places.iter().any(|place| point.starts_with(place)))
        .collect();
    found.sort_by_key(|point| std::cmp::Reverse(point.components().count()));
    found.dedup();
    Ok(found)
}

/// Unmounts every mount under `directory` once with `umount -f` (a dead
/// NFS export's mount is forced off; macOS has no lazy detach), then checks
/// that none is left.
///
/// A forced unmount leaves its folder, which the daemon would have removed:
/// in a linked mount home (#846) each empty folder is removed once
/// (`rmdir`, which never enters a mount), so a later mount of that name
/// finds its point free.
pub(crate) fn detach(directory: &Path) -> io::Result<()> {
    for point in under(directory)? {
        super::force_unmount(&point)?;
    }
    if !under(directory)?.is_empty() {
        return Err(io::Error::other("a mount under the local Sandbox remains"));
    }
    eject_prestaged_meta(directory);
    super::mount_table::eject_images_under(directory);
    if let Some(home) = linked_home(directory) {
        // The daemon's own work directory is under this mount home (#846),
        // so images it left attached are ejected there, not under `directory`.
        super::mount_table::eject_images_under(&home);
        if let Ok(entries) = std::fs::read_dir(&home) {
            for entry in entries.flatten() {
                drop(std::fs::remove_dir(entry.path()));
            }
        }
    }
    Ok(())
}

/// Clears the mount points `points` a daemon found dead left (records
/// layout 4: a Sandbox's other daemons keep serving theirs, so its folder
/// is not detached as a whole): each one still in the mount table is
/// forced off once with `umount -f`, none may remain, then each folder in
/// the environment's mount home `home` is removed once (`rmdir`, which
/// never enters a mount; one already gone or not empty is left), so the
/// next daemon of that Store finds the name free. A host `--path` folder
/// is the caller's and stays. A point is matched by its path or by its
/// folder's real path and its own name: a dead NFS point itself is never
/// resolved or `stat`ed, which can block on its soft mount while the
/// Sandbox's guard is held.
pub(crate) fn clear(points: &[PathBuf], home: &Path) -> io::Result<()> {
    for point in mounted(points)? {
        super::force_unmount(&point)?;
    }
    if !mounted(points)?.is_empty() {
        return Err(io::Error::other("a mount of the dead daemon remains"));
    }
    let home_real = home.canonicalize().ok();
    let in_home = |point: &&PathBuf| {
        point.starts_with(home)
            || home_real.as_deref().is_some_and(|r| {
                point.starts_with(r) || real(point).is_some_and(|p| p.starts_with(r))
            })
    };
    for point in points.iter().filter(in_home) {
        drop(std::fs::remove_dir(point));
    }
    Ok(())
}

/// The mount points of `points` in the mount table now, deepest first and
/// deduplicated, each matched by its path or by its folder's real path and
/// its own name (the table names real paths): the point itself is never
/// resolved or `stat`ed, which can block on a dead NFS soft mount.
pub(crate) fn mounted(points: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let table = super::mount_points()?;
    let mut found: Vec<PathBuf> = (points.iter())
        .flat_map(|point| [Some(point.clone()), real(point)])
        .flatten()
        .filter(|point| table.contains(point))
        .collect();
    found.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });
    found.dedup();
    Ok(found)
}

fn real(point: &Path) -> Option<PathBuf> {
    Some(
        point
            .parent()?
            .canonicalize()
            .ok()?
            .join(point.file_name()?),
    )
}

/// The target of `directory`'s `workspaces` when it is a link: the mount
/// home its daemon was given (#846). Read, never followed further.
fn linked_home(directory: &Path) -> Option<PathBuf> {
    std::fs::read_link(directory.join("workspaces"))
        .ok()
        .filter(|home| home.is_absolute())
}

fn eject_prestaged_meta(directory: &Path) {
    let pre_dir = directory.join("apfs-pre");
    let Ok(entries) = std::fs::read_dir(&pre_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("meta") {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Some(whole) = text.split_whitespace().next() {
                    let _ = layerfs_os::process::eject_disk(whole);
                }
            }
            let _ = std::fs::remove_file(&path);
        }
    }
}
