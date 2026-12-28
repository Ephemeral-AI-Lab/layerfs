//! A forced close acts on one set of a Sandbox's daemons (#1732): the
//! recorded daemon Stores are listed once and the same set drives both the
//! stop/delete loop and the mount-intent ending, so the daemons a close
//! stops and deletes are exactly the ones it judged. Driven through the real
//! `force_remove::close` entry, not a listing helper.
//!
//! Nothing runs a daemon: each daemon Store is a record folder written by
//! hand, of a process that has ended, which is all the close reads. The
//! close stops each recorded daemon (its process is gone, so only its Delete
//! is admitted), deletes its folder, then the environment and the Sandbox
//! folder.
#![cfg(unix)]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::{HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{discovery, DaemonRecord, Local};
use std::path::Path;

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A process that has ended, as a record of it names it.
fn ended() -> LocalProcess {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let seen = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    seen
}

/// A local daemon record named `name` at `directory`, of `process`.
fn local(name: &str, directory: &Path, process: (LocalProcess, u16)) -> DaemonRecord {
    DaemonRecord::local(Local {
        platform: "linux".to_owned(),
        name: name.to_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: directory.display().to_string(),
        port: Some(process.1),
        process: Some((
            process.0.pid,
            process.0.start,
            format!("{:032x}", process.0.boot.unwrap()),
        )),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    })
}

/// A Sandbox folder `folder`'s environment run folder `env`: a started host
/// Sandbox of machine `HOST_MACHINE` recording daemons of each Store in
/// `stores`, each of an ended process on its run folder.
fn recorded_sandbox(
    home: &std::path::Path,
    stores: &[&str],
) -> (layerfs_sandbox::route::machine::Host, std::path::PathBuf) {
    let host =
        layerfs_sandbox::lifecycle::force_remove::local_host(home, HOST_ENVIRONMENT).unwrap();
    let given =
        layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), HOST_ENVIRONMENT).unwrap();
    let env = paths::run_root(home).join(&given);
    std::fs::create_dir_all(&env).unwrap();
    let daemons: Vec<SdkValue> = (stores.iter())
        .map(|store| SdkValue::map([("store", t(store)), ("state", t("started"))]))
        .collect();
    write_record(
        &paths::sandbox_record(home, HOST_ENVIRONMENT),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t(HOST_ENVIRONMENT)),
            ("machine", t(HOST_MACHINE)),
            ("id", t(HOST_ENVIRONMENT)),
            ("environment", local(&given, &env, (ended(), 9)).to_record()),
            ("daemons", SdkValue::List(daemons)),
        ]),
    )
    .unwrap();
    let folder = paths::sandbox_dir(home, HOST_ENVIRONMENT);
    std::fs::create_dir_all(&folder).unwrap();
    for store in stores {
        let run = env.join("daemon").join(store);
        std::fs::create_dir_all(&run).unwrap();
        let records = discovery::daemon_dir(&folder, store);
        disk::private_dir(records.parent().unwrap()).unwrap();
        disk::private_dir(&records).unwrap();
        write_record(
            &records.join("record.json"),
            &local(&given, &run, (ended(), 9))
                .of_store(store, 4)
                .to_record(),
        )
        .unwrap();
    }
    (host, folder)
}

/// A forced close of a Sandbox with two daemons stops and deletes both: the
/// set it acts on is the set it recorded, and the Sandbox folder goes with
/// them. Each daemon of an ended process is found stopped, so only its
/// Delete is admitted, and neither daemon's folder outlives the close.
#[test]
fn a_forced_close_deletes_every_recorded_daemon_of_the_sandbox() {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-close-daemons-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let (host, folder) = recorded_sandbox(&home, &["alpha", "beta"]);

    // Both daemons are recorded before the close.
    assert!(discovery::daemon_dir(&folder, "alpha")
        .join("record.json")
        .is_file());
    assert!(discovery::daemon_dir(&folder, "beta")
        .join("record.json")
        .is_file());

    let closed = layerfs_sandbox::lifecycle::force_remove::close(&host, &[])
        .unwrap_or_else(|error| panic!("the close refuses: {} {}", error.code, error.message));
    assert_eq!(
        closed.get_text("kind").unwrap_or(""),
        "Closed",
        "{closed:?}"
    );

    // The Sandbox folder, and every daemon folder in it, are gone.
    assert!(
        !folder.exists(),
        "the Sandbox folder goes with its daemons: {}",
        folder.display()
    );
    assert!(
        discovery::daemon_record(&folder, "alpha")
            .unwrap()
            .is_none(),
        "alpha's daemon is deleted"
    );
    assert!(
        discovery::daemon_record(&folder, "beta").unwrap().is_none(),
        "beta's daemon is deleted"
    );
    // Nothing is left over: no daemon Store, no Workspace.
    assert!(
        discovery::daemon_stores(&folder).unwrap().is_empty(),
        "no daemon Store survives the close"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// A forced close of a Sandbox with one daemon deletes that daemon and the
/// Sandbox: the same path with a single Store, so the two-daemon case above
/// is not passing on an empty set.
#[test]
fn a_forced_close_deletes_the_one_recorded_daemon() {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-close-one-daemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let (host, folder) = recorded_sandbox(&home, &["only"]);

    assert!(discovery::daemon_dir(&folder, "only")
        .join("record.json")
        .is_file());

    let closed = layerfs_sandbox::lifecycle::force_remove::close(&host, &[])
        .unwrap_or_else(|error| panic!("the close refuses: {} {}", error.code, error.message));
    assert_eq!(
        closed.get_text("kind").unwrap_or(""),
        "Closed",
        "{closed:?}"
    );
    assert!(!folder.exists(), "the Sandbox folder goes");
    assert!(
        discovery::daemon_record(&folder, "only").unwrap().is_none(),
        "the daemon is deleted"
    );

    let _ = std::fs::remove_dir_all(&home);
}
