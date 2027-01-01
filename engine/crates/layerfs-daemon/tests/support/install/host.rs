//! External authenticated endpoints and complete small-root installation oracle.
use layerfs_daemon::{install::outcome::InstalledStore, store::BindRequest, Owner, OwnerConfig};
use layerfs_history::{BranchId, HistoryCatalogConfig, HistoryName, LayerStackId, WorkspaceId};
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
use layerfs_project::store::{InitRequest, ProjectApi, SealedProject};
use layerfs_protocol::duplex::{self, Connection};
use layerfs_storage::StoragePolicy;
use layerfs_telemetry::timer::Timing;
use std::{
    fs,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const CLIENT_PRIVATE: [u8; 32] = [51; 32];
pub const SERVER_PRIVATE: [u8; 32] = [52; 32];
pub const FILE_BYTES: usize = 150_017;
pub struct Fixture {
    pub directory: PathBuf,
    pub project: SealedProject,
}
/// The test runner binds a fresh FUSE device and unlinks the original.
/// A bind of the machine's own device must never let the daemon chmod it.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub fn private_fuse() -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    fs::symlink_metadata("/dev/fuse")
        .is_ok_and(|node| node.file_type().is_char_device() && node.nlink() == 0)
}

/// The kernel's shared FUSE control tree, mounted once in this namespace.
/// An actual daemon binds abort controls from it; without it the daemon
/// mounts its own in the directory above its Overlay file's, here this
/// fixture, where it outlives the daemon and blocks its removal. Needs root.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
pub fn shared_control() {
    use std::process::{Command, Stdio};
    // Once per test process: parallel tests would otherwise race to mount it.
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let shared = layerfs_fuse::mount::CONTROL;
        let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let mounted = table
            .lines()
            .any(|line| line.split(' ').nth(4) == Some(shared) && line.contains(" - fusectl "));
        if !mounted {
            let status = Command::new("mount")
                .args(["-t", "fusectl", "none", shared])
                .stdin(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "mount fusectl at {shared}: {status:?}");
        }
    });
}
impl Fixture {
    pub fn new(label: &str, locator: Option<&str>) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "layerfs-kernel-install-{}-{label}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        let source = directory.join("source");
        fs::create_dir(&source).unwrap();
        fs::create_dir(source.join(".git")).unwrap();
        fs::write(
            source.join("file"),
            (0..FILE_BYTES).map(|n| (n % 251) as u8).collect::<Vec<_>>(),
        )
        .unwrap();
        fs::hard_link(source.join("file"), source.join("alias")).unwrap();
        fs::write(source.join(".git/index"), b"complete index").unwrap();
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(
            std::ffi::OsStr::from_bytes(b"../opaque-\xff"),
            source.join(".git/link"),
        )
        .unwrap();
        let project = Timing::disabled("kernel.install.init", |timer| {
            ProjectApi::new().init(
                InitRequest {
                    source,
                    store: PersistenceConfig::sqlite(directory.join("sealed.sqlite"))
                        .with_sqlite_profile(SqlitePersistenceProfile::Normal),
                    locator: locator
                        .map(str::to_owned)
                        .unwrap_or_else(|| directory.join("store.sqlite").to_str().unwrap().into()),
                    policy: StoragePolicy::frozen_default(),
                    catalog: HistoryCatalogConfig {
                        binding_key: b"kernel-install".to_vec(),
                        cursor_key: [53; 32],
                        incarnation: 1,
                    },
                    stack: LayerStackId::from_authority([54; 16]),
                    stack_name: HistoryName::new("project").unwrap(),
                    branch: BranchId::from_authority([55; 16]),
                    branch_name: HistoryName::new("main").unwrap(),
                    scope_seed: [56; 32],
                    deadline: Instant::now() + Duration::from_secs(5),
                },
                timer,
            )
        })
        .0
        .unwrap();
        // Kernel source is absent for every daemon oracle, even on the same host.
        fs::remove_dir_all(directory.join("source")).unwrap();
        Self { directory, project }
    }
    pub fn cleanup(self) {
        fs::remove_dir_all(self.directory).unwrap();
    }
}
pub fn socket(stream: TcpStream) -> TcpStream {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
}
pub struct Worker<T>(Option<JoinHandle<T>>);
impl<T> Worker<T> {
    pub fn join(mut self) -> T {
        self.0.take().unwrap().join().unwrap()
    }
}
impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            let _ = thread.join();
        }
    }
}
pub fn pair<T: Send + 'static>(
    serve: impl FnOnce(&mut Connection) -> T + Send + 'static,
) -> (Connection, Worker<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = socket(
        TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
            .unwrap(),
    );
    let (server, _) = listener.accept().unwrap();
    let server = socket(server);
    let worker = Worker(Some(thread::spawn(move || {
        let mut channel = duplex::accept(
            server,
            &SERVER_PRIVATE,
            duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        )
        .unwrap();
        serve(&mut channel)
    })));
    let channel = duplex::initiate(
        client,
        &CLIENT_PRIVATE,
        duplex::public_key(&SERVER_PRIVATE).unwrap(),
    )
    .unwrap();
    (channel, worker)
}
pub fn oracle(installed: &InstalledStore, overlay: &Path) {
    use layerfs_content::{
        file::FileView,
        filesystem::{
            tree::{
                directory::read::{list_after, DirectoryReadWork},
                entries::TreeTable,
            },
            DirectoryRoot, FilesystemRootId, SymlinkTarget,
        },
        AuthenticatedObjects,
    };
    let owner = Owner::start(
        overlay,
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let bound = installed
        .opened
        .store
        .bind(
            owner.client(),
            BindRequest {
                branch: BranchId::from_bytes(installed.manifest.branch).unwrap(),
                workspace: WorkspaceId::from_authority([58; 32]).unwrap(),
            },
        )
        .unwrap();
    {
        let operation = bound.workspace.operation().unwrap();
        let root = bound.workspace.snapshot().unwrap().effective_root;
        assert_eq!(root.to_bytes(), installed.manifest.root);
        let tree = TreeTable::open(operation.client(), FilesystemRootId(root)).unwrap();
        let resolve = |path: &str| {
            let serial = tree.at(operation.client(), path).unwrap().expect(path);
            let value = tree.value(operation.client(), serial).unwrap();
            (serial, value.expect(path))
        };
        let list = |path: &str| {
            let root = DirectoryRoot(resolve(path).1.content_root);
            let work = &mut DirectoryReadWork::default();
            list_after(operation.client(), root, None, 32, 4096, work).unwrap()
        };
        assert_eq!(list("").entries.len(), 3);
        assert_eq!(list(".git").entries.len(), 2);
        assert_eq!(resolve("file"), resolve("alias"));
        for name in ["file", "alias", ".git/index"] {
            let (_, value) = resolve(name);
            Timing::disabled("installed.oracle", |timer| {
                let view =
                    FileView::open(operation.client(), value.content_root, timer.child("open"))?;
                let expected = if name == ".git/index" { 14 } else { FILE_BYTES };
                assert_eq!(view.logical_len(), expected as u64);
                for start in (0..expected).step_by(16 * 1024) {
                    let end = (start + 16 * 1024).min(expected);
                    let mut actual = Vec::new();
                    view.read_range(
                        operation.client(),
                        start as u64..end as u64,
                        &mut actual,
                        timer,
                    )?;
                    if name == ".git/index" {
                        assert_eq!(actual, b"complete index");
                    } else {
                        assert_eq!(
                            actual,
                            (start..end).map(|n| (n % 251) as u8).collect::<Vec<_>>()
                        );
                    }
                }
                Ok::<(), layerfs_content::ContentError>(())
            })
            .0
            .unwrap();
        }
        let link = resolve(".git/link").1.content_root;
        let link = operation.client().read_canonical(link).unwrap();
        assert_eq!(
            SymlinkTarget::decode(&link).unwrap().as_bytes(),
            b"../opaque-\xff"
        );
        assert!(operation.ports().failure().unwrap().is_none());
    }
    bound.workspace.close().unwrap();
    drop(bound);
    owner.stop().unwrap();
    println!("INSTALL_ROOT_ORACLE paths=6 full_regular_bytes={} hardlink=true raw_symlink=true host_sqlite={} daemon_sqlite={} work={:?}",2*FILE_BYTES+14,installed.manifest.host_sqlite,installed.manifest.daemon_sqlite.as_deref().unwrap(),installed.work);
}

/// The newest Commits of `branch` in an installed Store, read in this
/// process. Store calls are not served by the daemon (#352 F-020).
#[allow(dead_code)]
pub fn commits(
    manifest: &layerfs_protocol::provision::manifest::StoreManifest,
    branch: BranchId,
    limit: u16,
) -> layerfs_history::PageResult<layerfs_history::CommitRecord> {
    use layerfs_history::HistoryCatalog;
    let handles = layerfs_persistence::SqliteHandles::open_read_only(
        PersistenceConfig::sqlite(&manifest.locator)
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &manifest.binding,
        manifest.cursor_key,
    )
    .unwrap();
    handles
        .history
        .commit_history(&layerfs_history::CommitHistoryRequest {
            branch,
            start: None,
            cursor: None,
            limit,
        })
        .unwrap()
}
