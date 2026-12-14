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
    application::internals::{apfs::write_blank_apfsx_template, assemble_export},
    workspace::Service,
    Owner, OwnerConfig,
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

#[test]
fn mac_legacy_16g_template_not_prestaged_for_empty_or_tiny16k() {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIN_64G_BYTES: u64 = 60 * GIB;

    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("layerfs-apfs-prestage-16g-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let machine_dir = base.join("machine/macos-host");
    let run_dir = machine_dir.join("run");
    let mount_home = base.join("mounts");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&mount_home).unwrap();
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let apfs_cache = machine_dir.join("apfs-cache");
    fs::create_dir_all(&apfs_cache).unwrap();
    let tpl_16k = apfs_cache.join("template-16k.raw");

    let dummy_bin = base.join("dummy-daemon");
    fs::write(&dummy_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&dummy_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let provider = Runtime::Process(ProcessProvider::new(&run_dir).unwrap());
    let uid = nix::unistd::Uid::effective().as_raw();
    let gid = nix::unistd::Gid::effective().as_raw();
    let make_req = |name: &str| LaunchRequest {
        name: name.into(),
        daemon_executable: dummy_bin.clone(),
        daemon_config: b"unused".to_vec(),
        labels: vec![],
        startup_timeout: Duration::from_secs(2),
        options: ProviderLaunchOptions::Local {
            command_identity: CommandIdentity { uid, gid },
            environment: vec![],
            mount_home: Some(mount_home.clone()),
        },
    };
    let vol_total_bytes = |mnt: &std::path::Path| -> u64 {
        let st = nix::sys::statvfs::statvfs(mnt).unwrap();
        u64::from(st.blocks()).saturating_mul(st.fragment_size())
    };
    let seed_legacy_pre16k = |pre_dir: &std::path::Path| {
        let legacy_src = base.join("legacy-16k-seed.raw");
        if !legacy_src.is_file() {
            write_blank_apfsx_template(&legacy_src, 16_384, 16 * GIB).unwrap();
        }
        fs::create_dir_all(pre_dir).unwrap();
        let pool_raw = pre_dir.join("pool-1.raw");
        let _ = fs::remove_file(&pool_raw);
        layerfs_os::process::clonefile(&legacy_src, &pool_raw).unwrap();
        let (whole, vol_opt) =
            layerfs_os::process::di2_attach(pool_raw.to_str().unwrap(), None, true).unwrap();
        let vol = vol_opt.expect("legacy pre-16k slice volume");
        fs::write(pre_dir.join("pre-16k.meta"), format!("{whole}\t{vol}\n")).unwrap();
    };

    let fixture = installed::Fixture::built("apfs-prestage-16g", |_| 0);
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

    // 1. Seed a valid legacy 16 GiB `template-16k.raw`. Sandbox create must NOT
    //    pre-stage it (`pre-16k.meta`), and the Empty mount must upgrade
    //    `template-16k.raw` to 64 GiB and attach a 64 GiB volume.
    write_blank_apfsx_template(&tpl_16k, 16_384, 16 * GIB).unwrap();
    assert_eq!(fs::metadata(&tpl_16k).unwrap().len(), 16 * GIB);
    let mut sb_empty = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-legacy-empty")).unwrap()),
        dir: base.clone(),
    };
    let empty_pre_dir = run_dir.join("sb-legacy-empty/apfs-pre");
    let empty_prestaged = empty_pre_dir.join("pre-16k.meta").exists();
    let svc_empty = serve(&opened, &owner, &run_dir.join("sb-legacy-empty"));
    let (tok_e, ready_e) = mount_empty(&svc_empty, 91, &fixture);
    let mnt_e = PathBuf::from(&ready_e.directory);
    let empty_bytes = vol_total_bytes(&mnt_e);
    fs::write(mnt_e.join("probe.txt"), b"ok\n").unwrap();
    let c_reply = svc_empty
        .execute_control(&Request::Commit(CommitControl {
            token: tok_e,
            force: false,
            message: Some("seed-tiny16k".into()),
            expected: None,
        }))
        .unwrap()
        .reply;
    assert!(matches!(
        c_reply,
        Reply::Committed(CommitOutcome::Committed { .. })
    ));
    let u_reply = svc_empty
        .execute_control(&Request::Unmount(UnmountControl {
            token: tok_e,
            discard: true,
        }))
        .unwrap()
        .reply;
    assert!(matches!(u_reply, Reply::Unmounted(_)));
    drop(svc_empty);
    assert!(
        !empty_prestaged,
        "legacy 16 GiB template-16k.raw must not be pre-staged by Sandbox"
    );
    assert!(
        empty_bytes >= MIN_64G_BYTES,
        "Empty mount with legacy 16 GiB template must upgrade to 64 GiB, got {empty_bytes}"
    );
    assert_eq!(fs::metadata(&tpl_16k).unwrap().len(), 64 * GIB);

    // 2. Re-seed legacy 16 GiB `template-16k.raw` and clear `roots/` so the
    //    next mount takes the cold Tiny16k path (`probe.txt` at branch head).
    //    Sandbox must skip pre-staging, and Tiny16k must upgrade & mount 64 GiB.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let _ = fs::remove_file(&tpl_16k);
    write_blank_apfsx_template(&tpl_16k, 16_384, 16 * GIB).unwrap();
    assert_eq!(fs::metadata(&tpl_16k).unwrap().len(), 16 * GIB);
    let mut sb_tiny = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-legacy-tiny")).unwrap()),
        dir: base.clone(),
    };
    let tiny_pre_dir = run_dir.join("sb-legacy-tiny/apfs-pre");
    let tiny_prestaged = tiny_pre_dir.join("pre-16k.meta").exists();
    let svc_tiny = serve(&opened, &owner, &run_dir.join("sb-legacy-tiny"));
    let (tok_t, ready_t) = mount_empty(&svc_tiny, 92, &fixture);
    let mnt_t = PathBuf::from(&ready_t.directory);
    let tiny_bytes = vol_total_bytes(&mnt_t);
    let probe = fs::read(mnt_t.join("probe.txt")).unwrap();
    let u_reply = svc_tiny
        .execute_control(&Request::Unmount(UnmountControl {
            token: tok_t,
            discard: true,
        }))
        .unwrap()
        .reply;
    assert!(matches!(u_reply, Reply::Unmounted(_)));
    drop(svc_tiny);
    assert_eq!(probe, b"ok\n");
    assert!(
        !tiny_prestaged,
        "legacy 16 GiB template-16k.raw must not be pre-staged for Tiny16k"
    );
    assert!(
        tiny_bytes >= MIN_64G_BYTES,
        "Tiny16k mount with legacy 16 GiB template must upgrade to 64 GiB, got {tiny_bytes}"
    );
    assert_eq!(fs::metadata(&tpl_16k).unwrap().len(), 64 * GIB);

    // 3. Once upgraded to 64 GiB, Sandbox pre-stages `pre-16k.meta` again and
    //    Tiny16k claims it cleanly with 64 GiB virtual capacity. Also verify
    //    daemon-side rejection when a `< 64 GiB` `pool-1.raw` IS present in
    //    `apfs-pre/` for both Tiny16k and Empty mounts.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let mut sb_tiny64 = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-64g-tiny")).unwrap()),
        dir: base.clone(),
    };
    let tiny64_pre = run_dir.join("sb-64g-tiny/apfs-pre");
    assert!(
        tiny64_pre.join("pre-16k.meta").is_file(),
        "expected upgraded 64 GiB template-16k.raw to be pre-staged"
    );
    let svc_tiny64 = serve(&opened, &owner, &run_dir.join("sb-64g-tiny"));
    let (tok_t64, ready_t64) = mount_empty(&svc_tiny64, 93, &fixture);
    let mnt_t64 = PathBuf::from(&ready_t64.directory);
    let tiny64_bytes = vol_total_bytes(&mnt_t64);
    let tiny64_claimed = !tiny64_pre.join("pre-16k.meta").exists();
    let u_reply = svc_tiny64
        .execute_control(&Request::Unmount(UnmountControl {
            token: tok_t64,
            discard: true,
        }))
        .unwrap()
        .reply;
    assert!(matches!(u_reply, Reply::Unmounted(_)));
    drop(svc_tiny64);
    assert!(
        tiny64_claimed,
        "expected Tiny16k mount to claim 64 GiB pre-staged pre-16k.meta"
    );
    assert!(tiny64_bytes >= MIN_64G_BYTES);

    // Daemon-side rejection on Tiny16k when `< 64 GiB` pre-16k.meta is present.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let mut sb_reject_tiny = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-reject-tiny")).unwrap()),
        dir: base.clone(),
    };
    let reject_tiny_pre = run_dir.join("sb-reject-tiny/apfs-pre");
    // Reclaim the valid 64 GiB prestage, replace with a 16 GiB one, and mount Tiny16k.
    if let Some(whole) = fs::read_to_string(reject_tiny_pre.join("pre-16k.meta"))
        .ok()
        .and_then(|s| s.split_whitespace().next().map(str::to_owned))
    {
        let _ = fs::remove_file(reject_tiny_pre.join("pre-16k.meta"));
        let _ = layerfs_os::process::eject_disk(&whole);
        let _ = fs::remove_file(reject_tiny_pre.join("pool-1.raw"));
    }
    seed_legacy_pre16k(&reject_tiny_pre);
    let svc_rt = serve(&opened, &owner, &run_dir.join("sb-reject-tiny"));
    let (tok_rt, ready_rt) = mount_empty(&svc_rt, 94, &fixture);
    let mnt_rt = PathBuf::from(&ready_rt.directory);
    let rt_bytes = vol_total_bytes(&mnt_rt);
    fs::remove_file(mnt_rt.join("probe.txt")).unwrap();
    let c_reply = svc_rt
        .execute_control(&Request::Commit(CommitControl {
            token: tok_rt,
            force: false,
            message: Some("back-to-empty".into()),
            expected: None,
        }))
        .unwrap()
        .reply;
    assert!(matches!(
        c_reply,
        Reply::Committed(CommitOutcome::Committed { .. })
    ));
    let u_reply = svc_rt
        .execute_control(&Request::Unmount(UnmountControl {
            token: tok_rt,
            discard: true,
        }))
        .unwrap()
        .reply;
    assert!(matches!(u_reply, Reply::Unmounted(_)));
    drop(svc_rt);
    assert!(
        rt_bytes >= MIN_64G_BYTES,
        "daemon must reject < 64 GiB pre-staged Tiny16k image, got {rt_bytes}"
    );
    assert!(!reject_tiny_pre.join("pre-16k.meta").exists());
    assert!(!reject_tiny_pre.join("pool-1.raw").exists());

    // Daemon-side rejection on Empty when `< 64 GiB` pre-16k.meta is present.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let mut sb_reject_empty = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-reject-empty")).unwrap()),
        dir: base.clone(),
    };
    let reject_empty_pre = run_dir.join("sb-reject-empty/apfs-pre");
    if let Some(whole) = fs::read_to_string(reject_empty_pre.join("pre-16k.meta"))
        .ok()
        .and_then(|s| s.split_whitespace().next().map(str::to_owned))
    {
        let _ = fs::remove_file(reject_empty_pre.join("pre-16k.meta"));
        let _ = layerfs_os::process::eject_disk(&whole);
        let _ = fs::remove_file(reject_empty_pre.join("pool-1.raw"));
    }
    seed_legacy_pre16k(&reject_empty_pre);
    let svc_re = serve(&opened, &owner, &run_dir.join("sb-reject-empty"));
    let (tok_re, ready_re) = mount_empty(&svc_re, 95, &fixture);
    let mnt_re = PathBuf::from(&ready_re.directory);
    let re_bytes = vol_total_bytes(&mnt_re);
    let u_reply = svc_re
        .execute_control(&Request::Unmount(UnmountControl {
            token: tok_re,
            discard: true,
        }))
        .unwrap()
        .reply;
    assert!(matches!(u_reply, Reply::Unmounted(_)));
    drop(svc_re);
    assert!(
        re_bytes >= MIN_64G_BYTES,
        "daemon must reject < 64 GiB pre-staged Empty image, got {re_bytes}"
    );
    assert!(!reject_empty_pre.join("pre-16k.meta").exists());
    assert!(!reject_empty_pre.join("pool-1.raw").exists());

    owner.stop().unwrap();
    drop(opened);
    fixture.cleanup();
    for env in [
        &mut sb_empty,
        &mut sb_tiny,
        &mut sb_tiny64,
        &mut sb_reject_tiny,
        &mut sb_reject_empty,
    ] {
        let mut sb = env.sandbox.take().unwrap();
        sb.stop(1).unwrap();
        sb.delete().unwrap();
    }
    drop(sb_empty);
    drop(sb_tiny);
    drop(sb_tiny64);
    drop(sb_reject_tiny);
    drop(sb_reject_empty);
}

#[test]
fn mac_sandbox_create_does_not_prestage_cached_root() {
    const GIB: u64 = 1024 * 1024 * 1024;

    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("layerfs-apfs-no-preroot-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let machine_dir = base.join("machine/macos-host");
    let run_dir = machine_dir.join("run");
    let mount_home = base.join("mounts");
    let apfs_cache = machine_dir.join("apfs-cache");
    let roots_dir = apfs_cache.join("roots");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&mount_home).unwrap();
    fs::create_dir_all(&roots_dir).unwrap();
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    write_blank_apfsx_template(&roots_dir.join(format!("{hex}.raw")), 4096, 64 * GIB).unwrap();
    fs::write(roots_dir.join(format!("{hex}.manifest")), b"stub").unwrap();

    let dummy_bin = base.join("dummy-daemon");
    fs::write(&dummy_bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&dummy_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let provider = Runtime::Process(ProcessProvider::new(&run_dir).unwrap());
    let uid = nix::unistd::Uid::effective().as_raw();
    let gid = nix::unistd::Gid::effective().as_raw();
    let make_req = |name: &str| LaunchRequest {
        name: name.into(),
        daemon_executable: dummy_bin.clone(),
        daemon_config: b"unused".to_vec(),
        labels: vec![],
        startup_timeout: Duration::from_secs(2),
        options: ProviderLaunchOptions::Local {
            command_identity: CommandIdentity { uid, gid },
            environment: vec![],
            mount_home: Some(mount_home.clone()),
        },
    };

    // 1. With cached roots present and no template-16k.raw, sandbox create
    //    must not blindly clone or attach apfs-pre/root.raw.
    let mut sb_only_roots = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-only-roots")).unwrap()),
        dir: base.clone(),
    };
    let only_roots_pre = run_dir.join("sb-only-roots/apfs-pre");
    let only_roots_has_preroot =
        only_roots_pre.join("pre-root.meta").exists() || only_roots_pre.join("root.raw").exists();
    let mut sb = sb_only_roots.sandbox.take().unwrap();
    sb.stop(1).unwrap();
    sb.delete().unwrap();
    assert!(
        !only_roots_has_preroot,
        "sandbox create must not pre-stage guessed cached root (pre-root.meta / root.raw)"
    );

    // 2. When 64 GiB template-16k.raw also exists, sandbox create still
    //    pre-stages pre-16k.meta for Empty/Tiny16k, and still skips root.raw.
    let tpl_16k = apfs_cache.join("template-16k.raw");
    write_blank_apfsx_template(&tpl_16k, 16_384, 64 * GIB).unwrap();
    let mut sb_with_tpl = SandboxCleanup {
        sandbox: Some(provider.launch(make_req("sb-with-tpl")).unwrap()),
        dir: base.clone(),
    };
    let with_tpl_pre = run_dir.join("sb-with-tpl/apfs-pre");
    let has_pre16k = with_tpl_pre.join("pre-16k.meta").is_file();
    let with_tpl_has_preroot =
        with_tpl_pre.join("pre-root.meta").exists() || with_tpl_pre.join("root.raw").exists();
    let mut sb = sb_with_tpl.sandbox.take().unwrap();
    sb.stop(1).unwrap();
    sb.delete().unwrap();
    assert!(
        has_pre16k,
        "expected pre-16k.meta to still be pre-staged when 64 GiB template-16k.raw exists"
    );
    assert!(
        !with_tpl_has_preroot,
        "sandbox create must not pre-stage guessed cached root alongside pre-16k.meta"
    );
    drop(sb_only_roots);
    drop(sb_with_tpl);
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
