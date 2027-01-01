//! Invalid native topology must refuse before spawning or touching another
//! instance (records layout 4: a daemon start in a running environment).
#![cfg(target_os = "macos")]
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
static NEXT: AtomicUsize = AtomicUsize::new(0);
struct ProjectFixture {
    directory: PathBuf,
    project: layerfs_project::store::SealedProject,
}
impl ProjectFixture {
    fn new() -> Self {
        use layerfs_history::{BranchId, HistoryCatalogConfig, HistoryName, LayerStackId};
        use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
        let directory = std::env::temp_dir().join(format!(
            "sdk-existing-project-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory).unwrap();
        let source = directory.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("payload"), b"original complete project").unwrap();
        let request = layerfs_project::store::InitRequest {
            source,
            store: PersistenceConfig::sqlite(directory.join("store.sqlite"))
                .with_sqlite_profile(SqlitePersistenceProfile::Normal),
            locator: "/layerfs-store/global/store.sqlite".into(),
            policy: layerfs_storage::StoragePolicy::frozen_default(),
            catalog: HistoryCatalogConfig {
                binding_key: b"sdk-existing-project".to_vec(),
                incarnation: 1,
                cursor_key: [7; 32],
            },
            stack: LayerStackId::from_authority([3; 16]),
            stack_name: HistoryName::new("project").unwrap(),
            branch: BranchId::from_authority([4; 16]),
            branch_name: HistoryName::new("main").unwrap(),
            scope_seed: [5; 32],
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let project = layerfs_telemetry::timer::Timing::disabled("sdk.existing.project", |timer| {
            layerfs_project::store::ProjectApi::new().init(request, timer)
        })
        .0
        .unwrap();
        Self { directory, project }
    }
}
impl Drop for ProjectFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

use layerfs_protocol::{
    duplex,
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
};
use layerfs_protocol::{DaemonStore, KernelRoute};
use layerfs_sandbox::{
    process::ProcessProvider, spawn::LocalPaths, CommandIdentity, LaunchRequest,
    ProviderLaunchOptions, Runtime,
};
use layerfs_sandbox::{ProviderCreate, SandboxApi, SandboxPhase};
use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::Arc,
};

/// A host-process runtime over `<fixture>/runtime`, its environment `one`
/// (folders only, mounting in `<fixture>/home`), the paths of its daemon of
/// Store `s` and a well-formed start of that daemon on the fixture's Store.
fn native_create(
    fixture: &ProjectFixture,
    manifest: layerfs_protocol::provision::manifest::StoreManifest,
) -> (
    SandboxApi,
    layerfs_sandbox::Sandbox,
    LocalPaths,
    ProviderCreate,
) {
    let root = fixture.directory.join("runtime");
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let provider = ProcessProvider::new(&root).unwrap();
    let env_dir = provider.paths("one").unwrap().directory;
    let paths = LocalPaths::daemon(&env_dir, "s").unwrap();
    let mount_home = fixture.directory.join("home");
    let metadata = fs::metadata(&root).unwrap();
    let identity = CommandIdentity {
        uid: metadata.uid(),
        gid: metadata.gid(),
    };
    let options = ProviderLaunchOptions::Local {
        command_identity: identity,
        environment: vec![],
        mount_home: Some(mount_home.clone()),
    };
    let runtime = Runtime::Process(provider);
    let env = runtime
        .launch(LaunchRequest {
            name: "one".into(),
            daemon_executable: "/bin/false".into(),
            daemon_config: vec![],
            labels: vec![],
            startup_timeout: Duration::from_secs(1),
            options: options.clone(),
        })
        .ok()
        .unwrap();
    let setup = DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: [32; 32],
        control_peer: duplex::public_key(&[31; 32]).unwrap(),
        route: KernelRoute::Nfs,
        overlay: paths.overlay.display().to_string(),
        mounts: mount_home.display().to_string(),
        command_uid: identity.uid,
        command_gid: identity.gid,
        store: DaemonStore::Sqlite {
            locator: manifest.locator.clone(),
            install: Some(manifest),
        },
        limits: DaemonLimits {
            connections: 2,
            handshake_ms: 1000,
            cache_bytes: 65536,
            namespaces: 2,
            pager_kib: 1024,
            serial_low_water: 0,
        },
        idle_exit: None,
    };
    let request = ProviderCreate {
        setup,
        directory: paths.directory.clone(),
        store_file: Some(fixture.project.store.path.clone()),
        controller_private: [31; 32],
        daemon_peer: duplex::public_key(&[32; 32]).unwrap(),
        launch: LaunchRequest {
            name: "s".into(),
            daemon_executable: "/bin/false".into(),
            daemon_config: vec![],
            labels: vec![],
            startup_timeout: Duration::from_secs(1),
            options,
        },
    };
    let api = SandboxApi::with_runtime(Arc::new(runtime));
    (api, env, paths, request)
}

#[test]
fn native_resource_paths_are_validated_before_launch() {
    let fixture = ProjectFixture::new();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.51.0".into());
    let (api, env, paths, request) = native_create(&fixture, manifest);
    let root = fixture.directory.join("runtime");
    for field in ["overlay", "mounts", "store", "listen"] {
        let mut invalid = request.clone();
        match field {
            "overlay" => {
                invalid.setup.overlay = root.join("other/template.sqlite").display().to_string()
            }
            "mounts" => invalid.setup.mounts = root.join("other/workspaces").display().to_string(),
            "store" => {
                let inside = paths.directory.join("store.sqlite");
                let mut bad = fixture.project.manifest.clone();
                bad.locator = inside.display().to_string();
                bad.daemon_sqlite = Some("3.51.0".into());
                invalid.store_file = Some(inside);
                invalid.setup.store = DaemonStore::Sqlite {
                    locator: bad.locator.clone(),
                    install: Some(bad),
                };
            }
            _ => invalid.setup.listen = "0.0.0.0:30421".into(),
        }
        let selected = (&fixture.project.store, &fixture.project.manifest);
        let failure = api
            .start_daemon(&env, invalid, Some(selected))
            .err()
            .unwrap();
        assert_eq!(failure.phase, SandboxPhase::Validate);
        assert!(failure.runtime.is_none() && failure.control.is_none());
        assert!(!paths.directory.exists());
    }
}

/// The Store a create selects to install must be the existing project's
/// (its manifest, whatever the daemon's SQLite version): another is
/// refused before any launch or control effect. Ported from the docker
/// `sandbox_operations` test (D-8); the check holds for every backend.
#[test]
fn a_mismatched_existing_project_refuses_before_any_launch() {
    let fixture = ProjectFixture::new();
    let mut manifest = fixture.project.manifest.clone();
    manifest.root[0] ^= 1;
    let (api, env, paths, request) = native_create(&fixture, manifest);
    let selected = (&fixture.project.store, &fixture.project.manifest);
    let failure = api
        .start_daemon(&env, request, Some(selected))
        .err()
        .unwrap();
    assert_eq!(failure.phase, SandboxPhase::Validate);
    assert!(
        format!("{:?}", failure.cause).contains("selected existing Project"),
        "{:?}",
        failure.cause
    );
    assert!(failure.runtime.is_none() && failure.control.is_none() && failure.installed.is_none());
    assert!(!paths.directory.exists());
}

/// The matching project passes that check (with the daemon's own SQLite
/// version) and every other: the failure comes from the runtime's one
/// launch (here its Store file, at the manifest's locator, is absent).
#[test]
fn the_matching_existing_project_passes_to_the_launch() {
    let fixture = ProjectFixture::new();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.51.0".into());
    let (api, env, _paths, request) = native_create(&fixture, manifest);
    let selected = (&fixture.project.store, &fixture.project.manifest);
    let mut failure = api
        .start_daemon(&env, request, Some(selected))
        .err()
        .unwrap();
    let cause = format!("{:?}", failure.cause);
    assert!(cause.starts_with("Provider(LaunchFailure"), "{cause}");
    assert!(failure.control.is_none() && failure.installed.is_none());
    if let Some(mut runtime) = failure.runtime.take() {
        let _ = runtime.stop(1);
        let _ = runtime.delete();
    }
}
