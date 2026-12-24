//! Mounts of a PostgreSQL Store whose server takes connections and answers
//! none. The first starts a daemon, which waits for that server once, under
//! the Sandbox folder's guard; those that come meanwhile ask the server
//! themselves, beside it. So all are refused with the cause after one wait,
//! not one after the other, and whatever else needs the folder gets it then.
//!
//! A script stands for the daemon: it waits as long as the daemon's dial and
//! says what the daemon says.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_home::disk::{self, private_dir};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::discovery::sandbox_dir;
use layerfs_sandbox::route::machine::{Call, Deploy, Host, Message};
use layerfs_store::admin::open::args::PgSelection;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::data::project::record::discovery::guard;
use layerfs_workspace::route::dispatch;
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

const DAEMON: &[u8] = b"#!/bin/sh
sleep 1
echo 'cannot reach PostgreSQL Store' >&2
exit 1
";
/// Eight waits one after the other are longer, one is not.
const ONE_WAIT: Duration = Duration::from_secs(5);

fn host(home: &Path, url: &str) -> Host {
    let store = StoreRecord::connected("shop", "postgresql://127.0.0.1/db", "a", "layerfs", "on")
        .with("binding", SdkValue::Bytes(vec![7; 32]))
        .with("cursor", SdkValue::Bytes(vec![9; 32]));
    store.write(home).unwrap();
    Host {
        home: home.to_owned(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some("host".to_owned()),
        store_record: Some(store),
        store_path: None,
        deploy: Some(Deploy {
            sandbox: Some("process".to_owned()),
            local_dir: Some(home.join("runs").display().to_string()),
            daemon: Some(home.join("daemon").display().to_string()),
            ..Deploy::default()
        }),
        postgresql: Some(PgSelection {
            url: Some(url.to_owned()),
            ..PgSelection::default()
        }),
        message: Message::Absent,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    }
}

fn mount(name: &str) -> Call {
    Call::Mount {
        io_uring: false,
        branch: Some("dev".to_owned()),
        name: Some(name.to_owned()),
        writeback: false,
        allow_other: false,
        workspaces: None,
        target: None,
        force: false,
        caller: None,
    }
}

#[test]
fn mounts_that_meet_a_silent_server_are_refused_after_one_wait() {
    if layerfs_home::lock::flock::euid() == 0 {
        eprintln!("NOT_RUN: the process Sandbox requires a non-root command identity");
        return;
    }
    let home = std::env::temp_dir().join(format!("lfs-silent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    std::fs::create_dir(home.join("runs")).unwrap();
    let mut daemon = std::fs::OpenOptions::new();
    let daemon = daemon.write(true).create_new(true).mode(0o700);
    (daemon.open(home.join("daemon")).unwrap())
        .write_all(DAEMON)
        .unwrap();
    // the system takes the connections; nothing reads them
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let url = format!("postgresql://a:pw@127.0.0.1:{port}/db?connect_timeout=1");
    let call = || host(&home, &url);
    let directory = sandbox_dir(&call()).unwrap();
    private_dir(&directory).unwrap();
    let platform = if cfg!(target_os = "linux") {
        "linux"
    } else {
        "mac"
    };
    drop(layerfs_sandbox::lifecycle::boot::start((&call(), platform, None), &directory).unwrap());

    let asked = Instant::now();
    let mounts: Vec<_> = (0..8)
        .map(|at| (call(), mount(&format!("w{at}"))))
        .map(|(host, call)| std::thread::spawn(move || dispatch::call(host, call)))
        .collect();
    std::thread::sleep(Duration::from_millis(200));
    // what an unmount or a removal in this Sandbox takes
    drop(guard(&directory).unwrap());
    assert!(asked.elapsed() < ONE_WAIT, "{:?}", asked.elapsed());
    for mount in mounts {
        let refusal = mount.join().unwrap().unwrap_err();
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        let said = "cannot reach PostgreSQL Store shop's server at 127.0.0.1";
        assert!(refusal.message.contains(said), "{refusal:?}");
    }
    assert!(asked.elapsed() < ONE_WAIT, "{:?}", asked.elapsed());
    std::fs::remove_dir_all(home).unwrap();
}
