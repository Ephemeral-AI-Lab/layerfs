//! Store fixtures for the opt-in Windows acquisition checks. Each
//! instance owns a new directory. Leave the tree to the test runner.
use layerfs_os::windows_store::Directory;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) struct Temp {
    path: PathBuf,
    _directory: Directory,
}

impl Temp {
    pub(super) fn new(label: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = PathBuf::from(std::env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap());
        let path = root.join(format!("{label}-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        let directory = Directory::create(&path).unwrap();
        Self {
            path,
            _directory: directory,
        }
    }

    pub(super) fn join(&self, file: &str) -> PathBuf {
        self.path.join(file)
    }
}
