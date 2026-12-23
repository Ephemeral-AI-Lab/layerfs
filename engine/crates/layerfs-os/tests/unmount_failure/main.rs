//! Regression test for macOS `unmount_checked` when `getfsstat(MNT_NOWAIT)`
//! fails. Kept in its own test binary so interposing `getfsstat` and `unmount`
//! cannot affect `tests/facts`.
#![cfg(target_os = "macos")]

use nix::libc;
use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

static SERIAL: Mutex<()> = Mutex::new(());
static GETFSSTAT_CALLS: AtomicUsize = AtomicUsize::new(0);
static UNMOUNT_CALLS: AtomicUsize = AtomicUsize::new(0);

#[cfg_attr(
    any(target_arch = "x86", target_arch = "x86_64"),
    export_name = "getfsstat$INODE64"
)]
#[cfg_attr(not(any(target_arch = "x86", target_arch = "x86_64")), no_mangle)]
pub extern "C" fn getfsstat(
    _mntbufp: *mut libc::statfs,
    _bufsize: libc::c_int,
    _flags: libc::c_int,
) -> libc::c_int {
    GETFSSTAT_CALLS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: `__error()` returns the current thread's `errno` pointer on Darwin.
    unsafe {
        *libc::__error() = libc::EIO;
    }
    -1
}

#[no_mangle]
pub extern "C" fn unmount(_dir: *const libc::c_char, _flags: libc::c_int) -> libc::c_int {
    UNMOUNT_CALLS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: `__error()` returns the current thread's `errno` pointer on Darwin.
    unsafe {
        *libc::__error() = libc::EINVAL;
    }
    -1
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "layerfs-os-unmount-failure-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_returns_mount_table_error_without_unmounting(tag: &str, force: bool) {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new(tag);
    let getfsstat_before = GETFSSTAT_CALLS.load(Ordering::SeqCst);
    let unmount_before = UNMOUNT_CALLS.load(Ordering::SeqCst);
    let predicate_calls = AtomicUsize::new(0);

    let err = layerfs_os::process::unmount_checked(&dir.0, force, |_| {
        predicate_calls.fetch_add(1, Ordering::SeqCst);
        true
    })
    .expect_err("unmount_checked must fail when getfsstat fails");

    let getfsstat_delta = GETFSSTAT_CALLS.load(Ordering::SeqCst) - getfsstat_before;
    let unmount_delta = UNMOUNT_CALLS.load(Ordering::SeqCst) - unmount_before;

    assert_eq!(
        getfsstat_delta, 1,
        "mount_entries must invoke getfsstat once with no retry (force={force})"
    );
    assert_eq!(
        predicate_calls.load(Ordering::SeqCst),
        0,
        "identity predicate must not run when getfsstat fails (force={force})"
    );
    assert_eq!(
        unmount_delta, 0,
        "unmount(2) must not be called when getfsstat fails (force={force}); got error {err:?}"
    );
    assert_eq!(
        err.raw_os_error(),
        Some(libc::EIO),
        "must return the original getfsstat errno (EIO), not a fallback unmount error (force={force}): {err:?}"
    );
}

#[test]
fn unmount_checked_normal_returns_mount_table_error_without_unmounting() {
    assert_returns_mount_table_error_without_unmounting("normal", false);
}

#[test]
fn unmount_checked_force_returns_mount_table_error_without_unmounting() {
    assert_returns_mount_table_error_without_unmounting("force", true);
}
