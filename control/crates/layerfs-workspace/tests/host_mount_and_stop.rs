//! A host mount of a PostgreSQL Store and a stop of the host machine. A
//! stop reads no lease of such a Store, so the mount itself holds the
//! machine from its admission until it returns, and a stopped host machine
//! takes none.
//!
//! No server and no daemon run: the mount waits for its Store's lock, which
//! the test holds, and an empty file stands for this build's daemon. One
//! test, since it sets `LAYERFS_BUILD` for the whole process.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::json::parse;
use layerfs_home::names::{HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_home::reply::events::Events;
use layerfs_machine::MachineUsers;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::SandboxRecord;
use layerfs_sandbox::users::MACHINE;
use layerfs_store::admin::record::store::{lock, StoreRecord};
use layerfs_workspace::route::send::{mount, MountRequest};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

const STARTING: &str = "a host mount that is starting (stop again once it has ended)";

fn holders(home: &Path) -> Vec<String> {
    MACHINE.host_holders(home, HOST_MACHINE).unwrap()
}

fn host_mount(home: &Path) -> SdkRefusal {
    let request = MountRequest {
        project: "shop/api".to_owned(),
        host: true,
        branch: Some("work".to_owned()),
        ..MountRequest::default()
    };
    let mut quiet = |_| {};
    match mount(home, &mut Events::new(&mut quiet), &request) {
        Ok(_) => panic!("a mount with no server and no daemon"),
        Err(refusal) => refusal,
    }
}

/// Records the host machine, `stopped` or enabled, with `archive` as the
/// image archive Linux names (never read here).
fn machine(home: &Path, archive: &Path, state: &str) {
    let record = SdkValue::map([
        ("platform", SdkValue::text("host")),
        ("state", SdkValue::text(state)),
        (
            "image_archive",
            SdkValue::text(archive.display().to_string()),
        ),
    ]);
    write_record(&paths::machine_record(home, HOST_MACHINE), &record).unwrap();
}

#[test]
fn a_starting_host_mount_of_a_postgresql_store_holds_a_stop_and_a_stopped_host_takes_none() {
    if layerfs_home::lock::flock::euid() == 0 {
        eprintln!("NOT_RUN: a host mount runs as an ordinary user, never as root");
        return;
    }
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-pg-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    // where this build's daemon is: macOS `bin/`, Linux its bundle
    let build = home.join("build");
    let bundle = format!("bundle/linux-{}", std::env::consts::ARCH);
    for folder in ["bin", bundle.as_str()] {
        std::fs::create_dir_all(build.join(folder)).unwrap();
        std::fs::write(build.join(folder).join("layerfs-daemon"), b"").unwrap();
    }
    std::env::set_var("LAYERFS_BUILD", &build);
    let archive = build.join("bin").join("layerfs-daemon");
    machine(&home, &archive, "enabled");
    StoreRecord::connected("shop", "postgresql://127.0.0.1:1/db", "a", "layerfs", "on")
        .with_attached(HOST_MACHINE, true)
        .write(&home)
        .unwrap();
    layerfs_store::backend::postgresql::login::save(&home, "shop", "pw").unwrap();
    write_record(
        &paths::project_record(&home, "shop", "api"),
        &parse(r#"{"v":1,"name":"api"}"#).unwrap(),
    )
    .unwrap();
    let environment = r#"{"v":1,"layout":4,"name":"host","id":"host","machine":"HOST_MACHINE"}"#;
    write_record(
        &paths::sandbox_record(&home, HOST_ENVIRONMENT),
        &parse(&environment.replace("HOST_MACHINE", HOST_MACHINE)).unwrap(),
    )
    .unwrap();
    assert!(holders(&home).is_empty(), "{:?}", holders(&home));

    // the mount waits past its admission, with no daemon started yet
    let store = lock(&home, "shop").unwrap();
    let mounting = {
        let home = home.clone();
        std::thread::spawn(move || host_mount(&home))
    };
    let until = Instant::now() + Duration::from_secs(20);
    let entered = || {
        let record = SandboxRecord::read(&home, HOST_ENVIRONMENT).unwrap();
        record.unwrap().daemon_of("shop").is_some()
    };
    while !entered() && !mounting.is_finished() {
        assert!(Instant::now() < until, "the mount was never admitted");
        std::thread::sleep(Duration::from_millis(5));
    }
    let running = !mounting.is_finished();
    let during = holders(&home);
    drop(store);
    let refusal = mounting.join().unwrap();
    assert!(running, "the mount did not wait: {refusal:?}");
    assert_eq!(during, [STARTING], "{refusal:?}");
    // whoever can open the lock can hold it: this user alone
    let held = std::fs::metadata(paths::host_mount_lock(&home)).unwrap();
    assert_eq!(held.permissions().mode() & 0o777, 0o600);
    // the mount over with no daemon, nothing holds the machine
    assert!(holders(&home).is_empty(), "{:?}", holders(&home));

    machine(&home, &archive, "stopped");
    let refusal = host_mount(&home);
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    assert_eq!(
        refusal.message,
        format!("host machine {HOST_MACHINE} is stopped")
    );
    let start = format!("layerfs machine start {HOST_MACHINE}");
    assert_eq!(refusal.detail.get_text("fix"), Some(start.as_str()));
    // refused before its daemon's entry was written
    assert!(!entered(), "{refusal:?}");
    std::fs::remove_dir_all(&home).unwrap();
}
