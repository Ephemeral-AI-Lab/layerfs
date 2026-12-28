//! Reclaim of the test container's own memory cgroup, and nothing wider: the
//! kernel evicts the unreferenced pages, dentries and inodes charged to it,
//! which is what makes it send FORGET on a connection that stays mounted.
//!
//! A request reaches every mount of the cgroup, so also those of other tests,
//! in whatever process they run. The cgroup's folder is therefore locked: by
//! one test that reclaims, or by those whose checks need what the kernel
//! caches ([`kept`]).
use nix::fcntl::{Flock, FlockArg};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

/// The folder of the cgroup this process is a member of, read from its own
/// membership record.
fn cgroup() -> PathBuf {
    let membership = fs::read_to_string("/proc/self/cgroup").unwrap();
    let relative = (membership.lines())
        .find_map(|line| line.strip_prefix("0::"))
        .unwrap_or_else(|| panic!("precondition: a cgroup v2 membership: {membership}"));
    Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/'))
}

fn locked(folder: &Path, how: FlockArg) -> Flock<File> {
    let folder = File::open(folder).unwrap();
    Flock::lock(folder, how).unwrap_or_else(|(_, error)| panic!("the cgroup's lock: {error}"))
}

/// No test reclaims while this is held, so the kernel keeps what it caches.
pub fn kept() -> Flock<File> {
    locked(&cgroup(), FlockArg::LockShared)
}

/// The one test that may reclaim now.
pub struct Reclaim {
    file: PathBuf,
    _alone: Flock<File>,
}
impl Reclaim {
    /// Declared precondition, not a product effect: this container's cgroup
    /// interface must be writable so reclaim can be requested for it.
    pub fn own() -> Self {
        let folder = cgroup();
        let file = folder.join("memory.reclaim");
        let remount = Command::new("mount")
            .args(["-o", "remount,rw", "/sys/fs/cgroup"])
            .output()
            .unwrap();
        assert!(
            remount.status.success() && file.exists(),
            "precondition: container-scoped {} is required: {remount:?}",
            file.display()
        );
        let _alone = locked(&folder, FlockArg::LockExclusive);
        println!("reclaim scope: {}", file.display());
        Self { file, _alone }
    }
    /// One reclaim request to the kernel, for more than the cgroup can give
    /// back so that its dentry and inode lists are walked to the end. The
    /// kernel's own answer to the request is not a product result.
    pub fn request(&self) {
        let _ = OpenOptions::new()
            .write(true)
            .open(&self.file)
            .and_then(|mut file| file.write_all(b"1G"));
    }
}
