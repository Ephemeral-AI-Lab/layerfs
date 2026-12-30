//! A Sandbox's destroy killed on either side of the proof that its cgroup is
//! dead, in a build with the `sandbox-fault` feature. The Sandbox and its host
//! prerequisites are those of `lifecycle.rs`.
#![cfg(all(target_os = "linux", feature = "sandbox-fault"))]
use crate::lifecycle::{unavailable, Fixture};
use layerfs_sandbox::CommandIdentity;
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::{net::UnixListener, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn fault_host(home: &Path, run: &Path) -> layerfs_sandbox::route::machine::Host {
    let mut host = layerfs_sandbox::lifecycle::force_remove::local_host(home, "s1").unwrap();
    let deploy = host.deploy.as_mut().unwrap();
    deploy.local_dir = Some(run.display().to_string());
    deploy.container_prefix = Some(String::new());
    host
}

fn assert_cgroup_empty(group: &Path) {
    if !group.exists() {
        return;
    }
    let events = fs::read_to_string(group.join("cgroup.events")).unwrap();
    assert!(events.contains("populated 0"), "{events}");
    let procs = fs::read_to_string(group.join("cgroup.procs")).unwrap();
    assert!(procs.trim().is_empty(), "{procs}");
}

#[test]
fn namespace_destroy_fault_child() {
    let Some(home) = std::env::var_os("LAYERFS_DESTROY_TEST_HOME") else {
        return;
    };
    let home = PathBuf::from(home);
    let run = PathBuf::from(std::env::var_os("LAYERFS_DESTROY_TEST_RUN").unwrap());
    let host = fault_host(&home, &run);
    let directory = layerfs_home::disk::paths::sandbox_dir(&home, "s1");
    let result = layerfs_sandbox::lifecycle::destroy::destroy(
        &host,
        &directory,
        layerfs_sandbox::lifecycle::destroy::Runtime::Stop(0),
        &[],
    );
    result.unwrap();
}

/// Interrupt either side of cgroup death proof, then retry from the record.
#[test]
fn namespace_destroy_fault_gates_are_retryable() {
    if let Some(reason) = unavailable() {
        eprintln!("SKIPPED namespaces destroy fault gates: {reason}");
        return;
    }
    for point in ["destroy:AfterCgroupKill", "destroy:AfterKillProven"] {
        let fixture = Fixture::new(&format!("destroy-{}", std::process::id()));
        let home = fixture.base.join("home");
        layerfs_home::disk::private_dir(&home).unwrap();
        layerfs_home::disk::ensure(&home).unwrap();
        let host = fault_host(&home, &fixture.root);
        let name = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), "s1").unwrap();
        let launched = fixture.launch(&fixture.provider().unwrap(), &name).unwrap();
        let group = PathBuf::from(format!("/sys/fs/cgroup/layerfs/{}/", launched.identity()));
        let sandbox = layerfs_sandbox::Sandbox::Namespaces(Box::new(launched));
        let directory = layerfs_home::disk::paths::sandbox_dir(&home, "s1");
        std::fs::create_dir_all(&directory).unwrap();
        layerfs_sandbox::record::discovery::save_environment(
            &directory,
            &sandbox,
            ("s1", &name, CommandIdentity { uid: 501, gid: 20 }),
            (&host, "linux", None),
        )
        .unwrap();
        drop(sandbox);

        let socket = fixture.base.join("gate.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "destroy_fault::namespace_destroy_fault_child",
                "--test-threads=1",
            ])
            .env("LAYERFS_DESTROY_TEST_HOME", &home)
            .env("LAYERFS_DESTROY_TEST_RUN", &fixture.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
            .env("LAYERFS_STAGE_GATE", &socket)
            .env("LAYERFS_STAGE_POINT", point);
        let mut child = command.spawn().unwrap();
        let (stream, _) = listener.accept().unwrap();
        let mut announced = String::new();
        BufReader::new(&stream).read_line(&mut announced).unwrap();
        assert_eq!(announced.trim(), point);
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(9), "{point}");
        drop(stream);
        assert!(directory.join("record.json").is_file(), "{point}");

        layerfs_sandbox::lifecycle::destroy::destroy(
            &host,
            &directory,
            layerfs_sandbox::lifecycle::destroy::Runtime::Stop(0),
            &[],
        )
        .unwrap();
        assert!(!directory.exists(), "{point}");
        assert_cgroup_empty(&group);
    }
}
