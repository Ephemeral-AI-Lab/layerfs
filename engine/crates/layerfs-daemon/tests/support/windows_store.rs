//! Native Store for daemon tests with an explicit private NTFS parent.
//! A private call or registered unmount retires its file. Merely stopping
//! the owner of an unretired request must preserve that file.
#[allow(dead_code)]
#[path = "../windows_nfs/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "../windows_nfs/test_store.rs"]
mod test_store;

use layerfs_history::{BranchId, LayerStackId};
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub(super) const BINDING: &[u8] = fixture::BINDING;
pub(super) const CURSOR: [u8; 32] = fixture::CURSOR;

pub struct Fixture {
    unretired_request: bool,
    pub directory: PathBuf,
    pub config: PersistenceConfig,
    pub branch: BranchId,
}

impl Fixture {
    pub fn built(label: &str, build: impl FnOnce(&Path) -> usize) -> Self {
        let host = Self::empty(label, false);
        let input = host.directory.join("input");
        fs::create_dir(&input).unwrap();
        assert_eq!(build(&input), 0);
        assert!(fs::read_dir(input).unwrap().next().is_none());
        host
    }

    pub fn empty(label: &str, unretired_request: bool) -> Self {
        assert!(env::var_os("LAYERFS_TEST_POSTGRES_URL").is_none());
        let parent = PathBuf::from(env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap());
        assert!(parent.is_absolute());
        let dir = parent.join(format!("{label}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let directory = dir.join("runtime");
        let database = dir.join("database");
        fs::create_dir(&directory).unwrap();
        fs::create_dir(&database).unwrap();
        let path = database.join("store.sqlite");
        let (_, branch) =
            test_store::sqlite(path.clone(), "main", LayerStackId::from_authority([23; 16]));
        let config =
            PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal);
        Self {
            unretired_request,
            directory,
            config,
            branch,
        }
    }

    pub fn cleanup(self) {
        assert!(!self.directory.join("1.sqlite").try_exists().unwrap());
        let second = self.directory.join("2.sqlite");
        if self.unretired_request {
            assert!(second.metadata().unwrap().len() > 0);
        } else {
            assert!(!second.try_exists().unwrap());
        }
        assert!(!self.directory.join("3.sqlite").try_exists().unwrap());
        eprintln!(
            "NOT_CLEANED private test files in {}",
            self.directory.display()
        );
    }
}
