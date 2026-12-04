//! A daemon that stops before its listener can report a PostgreSQL reach failure.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use layerfs_home::disk;
use layerfs_protocol::{DaemonStore, StoreAuthority};
use layerfs_sandbox::lifecycle::{boot, serve::OpenedStore};
use layerfs_sandbox::record::discovery::sandbox_dir;
use layerfs_sandbox::route::machine::{Deploy, Host, Message};
use std::os::unix::fs::PermissionsExt;

#[test]
fn a_daemon_that_made_no_connection_carries_the_caller_s_hint() {
    if nix::unistd::geteuid().is_root() || nix::unistd::getegid().as_raw() == 0 {
        eprintln!("NOT_RUN: the process Sandbox requires a non-root command identity");
        return;
    }
    let home = std::env::temp_dir().join(format!("layerfs-unreached-{}", std::process::id()));
    disk::ensure(&home).unwrap();
    let run = home.join("run");
    std::fs::create_dir(&run).unwrap();
    let daemon = home.join("test-daemon");
    std::fs::write(
        &daemon,
        "#!/bin/sh\nprintf '%s\\n' 'cannot reach PostgreSQL Store' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut host = Host {
        home: home.clone(),
        store: "pg".to_owned(),
        project: "api".to_owned(),
        sandbox: Some("host".to_owned()),
        store_record: None,
        store_path: None,
        deploy: Some(Deploy {
            sandbox: Some("process".to_owned()),
            local_dir: Some(run.display().to_string()),
            daemon: Some(daemon.display().to_string()),
            ..Deploy::default()
        }),
        postgresql: None,
        message: Message::Absent,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    };
    let directory = sandbox_dir(&host).unwrap();
    std::fs::create_dir_all(&directory).unwrap();
    let environment = boot::start(
        (
            &host,
            if cfg!(target_os = "linux") {
                "linux"
            } else {
                "mac"
            },
            None,
        ),
        &directory,
    )
    .unwrap();
    let hint = "give the Store a host the machine reaches";
    for (url, hint, expected) in [
        (
            "postgresql://db.example/database",
            Some(hint),
            format!(" at db.example; {hint}"),
        ),
        (
            "postgresql://10.0.0.5/database",
            None,
            " at 10.0.0.5".to_owned(),
        ),
        ("dbname=database", None, String::new()),
    ] {
        host.reach_hint = hint.map(str::to_owned);
        let store = OpenedStore::Postgres(Box::new(DaemonStore::Postgres {
            url: url.to_owned(),
            schema: "layerfs".to_owned(),
            synchronous_commit: "local".to_owned(),
            authority: StoreAuthority {
                binding: vec![1; 32],
                cursor_key: [2; 32],
            },
        }));
        let Err(refusal) = boot::start_daemon(&host, environment.clone(), store, 1) else {
            panic!("the test daemon exited before reporting a listener");
        };
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        assert_eq!(refusal.message, format!("Sandbox host did not start: its daemon cannot reach PostgreSQL Store pg's server{expected}"));
        assert_eq!(
            refusal.detail.get("removed"),
            Some(&layerfs_protocol::sdk::SdkValue::Bool(true))
        );
    }
    drop(environment);
    std::fs::remove_dir_all(home).unwrap();
}
