//! The free stage: ends the FUSE connections killed processes wait on. A
//! daemon killed while a thread of it writes a cache notification to
//! `/dev/fuse` can stay for good: the kernel makes that write wait for a
//! page or a folder a program holds until the daemon answers it, which it no
//! longer does, and the write keeps the connection open. A program with a
//! request in such a connection stays too, and with them the Sandbox's PID 1.
//!
//! The Sandbox's init stages can have ended by then, so its mount namespaces
//! are found through what is still there: every thread in the cgroups at or
//! below the one named. In each namespace each FUSE mount under the
//! Sandbox's Workspace mount home (`SANDBOX_MOUNTS`) is forced off
//! ([`super::clear::force_off`]), but for a connection this process's own
//! namespace also mounts: a stage killed before it had the Sandbox's root
//! still sees a copy of the machine's mounts, which are not the Sandbox's.
//! The caller has killed those cgroups first,
//! so nothing there still works on a Workspace. Nothing is retried.
use layerfs_sandbox::{backend::namespaces::linux::mounts::fuse_under, SANDBOX_MOUNTS};
use nix::{
    errno::Errno,
    sched::{setns, CloneFlags},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Frees what the cgroups at or below the one named hold and exits 0, or
/// fails naming the first thread it could not look at or mount it could not
/// force off (the later ones are still tried).
pub(super) fn run(arguments: &[OsString]) -> Result<i32, String> {
    let [group] = arguments else {
        return Err(super::USAGE.to_owned());
    };
    let group = Path::new(group);
    let mut threads = Vec::new();
    collect(group, &mut threads)
        .map_err(|error| format!("reading the threads of {}: {error}", group.display()))?;
    // all read through this process's own /proc, before a namespace is entered
    let own = fs::read_to_string("/proc/self/mountinfo")
        .map_err(|error| format!("reading this process's mounts: {error}"))?;
    let outside: BTreeSet<u32> = fuse_under(&own, Path::new("/"))
        .into_iter()
        .map(|(_, _, connection)| connection)
        .collect();
    let mut failed = None;
    let mut spaces = BTreeMap::new();
    for thread in threads {
        match look(thread) {
            Ok(Some((space, inode, table))) => {
                let (_, _, of) = spaces.entry(inode).or_insert((space, table, Vec::new()));
                of.push(thread);
            }
            Ok(None) => {}
            Err(error) => {
                failed.get_or_insert(format!("the mounts of killed thread {thread}: {error}"));
            }
        }
    }
    // a thread still in the group is the one listed before: a killed group
    // starts none, and an ended one's id could be another's by now
    let mut still = Vec::new();
    collect(group, &mut still)
        .map_err(|error| format!("reading the threads of {}: {error}", group.display()))?;
    for (space, table, of) in spaces.into_values() {
        if !of.iter().any(|thread| still.contains(thread)) {
            continue;
        }
        let points: Vec<PathBuf> = fuse_under(&table, Path::new(SANDBOX_MOUNTS))
            .into_iter()
            .filter(|(_, _, connection)| !outside.contains(connection))
            .map(|(_, at, _)| at)
            .collect();
        if let Err(error) = setns(space, CloneFlags::CLONE_NEWNS) {
            failed.get_or_insert(format!("entering a killed thread's mounts: {error}"));
            continue;
        }
        for point in points {
            match super::clear::force_off(&point) {
                // not a mount (any more): forced off through another namespace
                Ok(()) | Err(Errno::EINVAL | Errno::ENOENT) => {}
                Err(error) => {
                    failed.get_or_insert(format!("forcing {} off: {error}", point.display()));
                }
            }
        }
    }
    match failed {
        None => Ok(0),
        Some(error) => Err(error),
    }
}

/// Thread `thread`'s mount namespace, its inode and its mount table. `None`
/// for one that has ended or is ending: it waits for nothing.
fn look(thread: u32) -> io::Result<Option<(File, u64, String)>> {
    let of = |name: &str| format!("/proc/{thread}/{name}");
    let looked = (|| {
        let space = File::open(of("ns/mnt"))?;
        let inode = space.metadata()?.ino();
        Ok((space, inode, fs::read_to_string(of("mountinfo"))?))
    })();
    match looked {
        Ok(found) => Ok(Some(found)),
        // an ending thread has no namespace any more
        Err(error) if ended(&error) || !Path::new(&of("")).exists() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether `error` says that what was looked at is gone.
fn ended(error: &io::Error) -> bool {
    let gone = [Errno::ENOENT, Errno::ESRCH, Errno::EINVAL, Errno::ENODEV];
    (error.raw_os_error()).is_some_and(|code| gone.contains(&Errno::from_raw(code)))
}

/// Adds the threads of cgroup `group` and of the groups below it. A group
/// that is gone, or goes meanwhile, has none.
fn collect(group: &Path, threads: &mut Vec<u32>) -> io::Result<()> {
    let read = (|| {
        let text = fs::read_to_string(group.join("cgroup.threads"))?;
        Ok((text, fs::read_dir(group)?.collect::<io::Result<Vec<_>>>()?))
    })();
    let (text, entries) = match read {
        Err(error) if ended(&error) => return Ok(()),
        other => other?,
    };
    threads.extend(
        text.lines()
            .filter_map(|line| line.trim().parse::<u32>().ok()),
    );
    for entry in entries {
        // a group's own files are files; its child groups are folders
        if entry.file_type()?.is_dir() {
            collect(&entry.path(), threads)?;
        }
    }
    Ok(())
}
