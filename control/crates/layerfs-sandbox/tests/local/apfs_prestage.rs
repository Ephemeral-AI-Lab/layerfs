//! Verifies that creating a macOS process Sandbox builds nothing while the
//! machine has no `template-16k.raw`; that the first empty-root mount of its
//! daemon's production serving still attaches APFSX, building the template on
//! that mount path, so an application database there can use WAL; and that
//! once the machine has it, the next Sandbox pre-stages one unified
//! `pool-1.raw` (`pre-16k.meta`) up front so its first Empty or Tiny16k mount
//! claims the pre-staged slice.
#![cfg(target_os = "macos")]
#[allow(dead_code)]
#[path = "../../../../../engine/crates/layerfs-daemon/tests/support/installed_store.rs"]
mod installed;

use layerfs_daemon::{
    application::internals::assemble_export, workspace::Service, Owner, OwnerConfig,
};
use layerfs_history::{CommitOutcome, WorkspaceId};
use layerfs_protocol::{
    daemon::{CommitControl, ReadyMount, Reply, Request, UnmountControl, WorkspaceToken},
    duplex,
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
    DaemonStore, KernelRoute,
};
use layerfs_sandbox::process::ProcessProvider;
use layerfs_sandbox::{CommandIdentity, LaunchRequest, ProviderLaunchOptions, Runtime};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::store::open::open_store_observed;
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command, time::Duration};

struct SandboxCleanup {
    sandbox: Option<layerfs_sandbox::Sandbox>,
    dir: PathBuf,
}

impl Drop for SandboxCleanup {
    fn drop(&mut self) {
        if let Some(mut sb) = self.sandbox.take() {
            let _ = sb.stop(1);
            let _ = sb.delete();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn mac_sandbox_create_builds_no_template_and_prestages_pool_once_the_machine_has_one() {
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("layerfs-apfs-prestage-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let machine_dir = base.join("machine/macos-host");
    let run_dir = machine_dir.join("run");
    let mount_home = base.join("mounts");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&mount_home).unwrap();
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let apfs_cache = machine_dir.join("apfs-cache");
    let tpl_16k = apfs_cache.join("template-16k.raw");
    assert!(!tpl_16k.exists());

    let dummy_bin = base.join("dummy-daemon");
    fs::write(&dummy_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&dummy_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let provider = Runtime::Process(ProcessProvider::new(&run_dir).unwrap());
    let uid = nix::unistd::Uid::effective().as_raw();
    let gid = nix::unistd::Gid::effective().as_raw();
    let make_req = |name: &str, env: Vec<(String, String)>| LaunchRequest {
        name: name.into(),
        daemon_executable: dummy_bin.clone(),
        daemon_config: b"unused".to_vec(),
        labels: vec![],
        startup_timeout: Duration::from_secs(2),
        options: ProviderLaunchOptions::Local {
            command_identity: CommandIdentity { uid, gid },
            environment: env,
            mount_home: Some(mount_home.clone()),
        },
    };

    // 1. With `LAYERFS_MACOS_ROUTE=nfs`, pre-staging must stay skipped.
    let mut nfs_env = provider
        .launch(make_req(
            "sb-nfs",
            vec![("LAYERFS_MACOS_ROUTE".into(), "nfs".into())],
        ))
        .unwrap();
    assert!(
        !tpl_16k.exists(),
        "NFS route must not build template-16k.raw during sandbox create"
    );
    assert!(!run_dir.join("sb-nfs/apfs-pre").exists());
    nfs_env.stop(1).unwrap();
    nfs_env.delete().unwrap();

    // 2. With the default APFS route and no `template-16k.raw`, `sandbox
    //    create` builds no template and pre-stages nothing.
    let mut first_env = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-first", vec![])).unwrap()),
        dir: base.clone(),
    };
    assert!(
        !tpl_16k.exists(),
        "sandbox create must not build template-16k.raw"
    );
    assert!(!run_dir.join("sb-first/apfs-pre").exists());
    let fixture = installed::Fixture::built("apfs-prestage", |_| 0);
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &base.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    // 3. The first empty-root mount of that Sandbox's daemon serving, as
    //    production assembles it (cold-NFS route on), attaches APFSX: it
    //    builds the machine's `template-16k.raw` on its mount path, and an
    //    application SQLite database there gets WAL. Facts are read before
    //    the unmount and asserted after it, so a failure leaves no mount.
    let service = serve(&opened, &owner, &run_dir.join("sb-first"));
    let (token, ready) = mount_empty(&service, 98, &fixture);
    let first_mnt = PathBuf::from(&ready.directory);
    let fs_type = nix::sys::statfs::statfs(&first_mnt)
        .map(|stat| stat.filesystem_type_name().to_owned())
        .unwrap();
    let built_by_ready = tpl_16k.is_file();
    let sqlite = Command::new("/usr/bin/sqlite3")
        .current_dir(&first_mnt)
        .args([
            "-bail",
            "app.db",
            "PRAGMA journal_mode=WAL; CREATE TABLE item(value); \
             INSERT INTO item VALUES (7); SELECT value FROM item;",
        ])
        .output()
        .unwrap();
    let u_reply = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .unwrap()
        .reply;
    assert!(matches!(u_reply, Reply::Unmounted(_)));
    drop(service);
    assert_eq!(
        fs_type, "apfs",
        "the first empty-root mount must attach APFSX, not NFSv3"
    );
    assert!(
        built_by_ready,
        "expected the first empty-root mount to build template-16k.raw"
    );
    assert!(sqlite.status.success(), "sqlite3: {sqlite:?}");
    assert_eq!(
        String::from_utf8_lossy(&sqlite.stdout),
        "wal\n7\n",
        "an application database on the first empty-root mount must get WAL"
    );

    // 4. The next Sandbox on the machine pre-stages one unified `pre-16k.meta`
    //    (shared by Empty pool and Tiny16k, avoiding duplicate attaches).
    let mut apfs_env = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-apfs", vec![])).unwrap()),
        dir: base.clone(),
    };
    let sb_dir = run_dir.join("sb-apfs");
    let pre_dir = sb_dir.join("apfs-pre");
    assert!(
        pre_dir.join("pre-16k.meta").is_file(),
        "expected pre-16k.meta to be pre-staged"
    );
    assert!(
        !pre_dir.join("pre-tiny16k.meta").exists(),
        "expected unified pre-16k.meta without redundant duplicate pre-tiny16k.meta"
    );

    // 5. First empty-root mount inside this sandbox must adopt `pre-16k.meta`
    //    (consuming it) and mount a 16 KiB APFSX volume.
    let service = serve(&opened, &owner, &sb_dir);
    let (token, ready) = mount_empty(&service, 99, &fixture);
    let mnt_path = PathBuf::from(&ready.directory);
    assert!(
        !pre_dir.join("pre-16k.meta").exists(),
        "expected empty-root mount to claim pre-staged pre-16k.meta"
    );
    let frag = nix::sys::statvfs::statvfs(&mnt_path)
        .unwrap()
        .fragment_size();
    assert_eq!(frag, 16_384, "expected 16 KiB APFSX block size");

    fs::write(mnt_path.join("probe.txt"), b"ok\n").unwrap();
    let c_reply = service
        .execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: Some("empty-add".into()),
            expected: None,
        }))
        .unwrap()
        .reply;
    assert!(matches!(
        c_reply,
        Reply::Committed(CommitOutcome::Committed { .. })
    ));
    let u_reply = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: false,
        }))
        .unwrap()
        .reply;
    assert!(matches!(u_reply, Reply::Unmounted(_)));

    drop(service);
    owner.stop().unwrap();
    drop(opened);
    fixture.cleanup();
    for env in [&mut first_env, &mut apfs_env] {
        let mut sb = env.sandbox.take().unwrap();
        sb.stop(1).unwrap();
        sb.delete().unwrap();
    }
    drop(first_env);
    drop(apfs_env);
}

/// The export serving a production daemon of `sb_dir` (folder `daemon/s0`,
/// overlay template `overlay/template.sqlite`) starts with
/// ([`assemble_export`]), under a control Service.
fn serve(
    opened: &layerfs_store_service::store::open::OpenedStore,
    owner: &Owner,
    sb_dir: &std::path::Path,
) -> Service {
    let own = sb_dir.join("daemon/s0");
    fs::create_dir_all(own.join("overlay")).unwrap();
    let setup = DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: [82; 32],
        control_peer: duplex::public_key(&[81; 32]).unwrap(),
        route: KernelRoute::Nfs,
        overlay: own.join("overlay/template.sqlite").display().to_string(),
        mounts: sb_dir.join("workspaces").display().to_string(),
        command_uid: nix::unistd::Uid::effective().as_raw(),
        command_gid: nix::unistd::Gid::effective().as_raw(),
        limits: DaemonLimits {
            connections: 8,
            handshake_ms: 10_000,
            idle_ttl_ms: 60_000,
            request_deadline_ms: 60_000,
            cache_bytes: 1024 * 1024,
            namespaces: 16,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        store: DaemonStore::Sqlite {
            locator: own.join("store.sqlite").display().to_string(),
            install: None,
        },
        idle_exit: None,
    };
    let export = assemble_export(&setup)
        .unwrap()
        .expect("macOS serves the export route");
    Service::with_export(opened.store.clone(), owner, export)
}

/// Mounts the fixture's empty branch as Workspace `[id; 32]`, attached.
fn mount_empty(
    service: &Service,
    id: u8,
    fixture: &installed::Fixture,
) -> (WorkspaceToken, Box<ReadyMount>) {
    let Reply::Bound { token, .. } = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            branch: fixture.branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let Reply::Ready(ready) = service
        .execute_control(&Request::Attach(token))
        .unwrap()
        .reply
    else {
        panic!("expected Ready reply");
    };
    (token, ready)
}
