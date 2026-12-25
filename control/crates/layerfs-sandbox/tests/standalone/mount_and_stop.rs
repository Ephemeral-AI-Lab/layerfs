//! A `machine stop` of the host machine in the process that is starting a
//! host mount: the stop closes this process's idle Store copies first, and
//! the mount still holds the machine until its daemon is recorded.
//!
//! Nothing runs a daemon: an empty file stands for this build's. One test,
//! since it sets `LAYERFS_BUILD` for the whole process.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::json::parse;
use layerfs_home::names::{StoreName, HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::Outcome;
use layerfs_machine::MachineUsers;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::SandboxRecord;
use layerfs_sandbox::route::machine::send::{on_machine, Asked};
use layerfs_sandbox::route::machine::{Call, Host};
use layerfs_sandbox::users::MACHINE;
use layerfs_store::admin::open::close::close_idle;
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
use std::path::Path;
use std::time::Duration;

/// What holds the host machine, as a stop reads it.
fn holders(home: &Path) -> SdkValue {
    let held = MACHINE.host_holders(home, HOST_MACHINE).unwrap();
    SdkValue::List(held.into_iter().map(SdkValue::Text).collect())
}

/// Stands for the mount before it takes the environment's turn and starts a
/// daemon: the stop's read comes here.
fn stopped_meanwhile(host: Host, _call: Call) -> Outcome {
    Ok(holders(Path::new(&host.home)))
}

#[test]
fn a_host_mount_on_its_way_holds_a_stop_in_its_own_process() {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-mount-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let build = home.join("build");
    // where this build's daemon is: macOS `bin/`, Linux its bundle
    let bundle = format!("bundle/linux-{}", std::env::consts::ARCH);
    for folder in ["bin", bundle.as_str()] {
        std::fs::create_dir_all(build.join(folder)).unwrap();
        std::fs::write(build.join(folder).join("layerfs-daemon"), b"").unwrap();
    }
    std::env::set_var("LAYERFS_BUILD", &build);
    // Linux also names an image archive, never read here
    let archive = build.join("bin").join("layerfs-daemon");
    let machine = paths::machine_record(&home, HOST_MACHINE);
    let chosen = SdkValue::map([
        ("platform", SdkValue::text("host")),
        (
            "image_archive",
            SdkValue::text(archive.display().to_string()),
        ),
    ]);
    write_record(&machine, &chosen).unwrap();
    let source = home.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"a\n").unwrap();
    let store = StoreName::parse("shop").unwrap();
    create(&home, &store, None).unwrap();
    add_project(&ProjectAdd {
        home: home.clone(),
        store,
        name: "api".to_owned(),
        source,
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    close_idle(Duration::ZERO);
    let entry = r#"{"v":1,"layout":4,"name":"host","id":"host","machine":"HOST_MACHINE","daemons":[{"store":"shop","state":"starting"}]}"#;
    write_record(
        &paths::sandbox_record(&home, HOST_ENVIRONMENT),
        &parse(&entry.replace("HOST_MACHINE", HOST_MACHINE)).unwrap(),
    )
    .unwrap();
    let nothing = SdkValue::List(Vec::new());
    assert_eq!(holders(&home), nothing);

    let record = SandboxRecord::read(&home, HOST_ENVIRONMENT)
        .unwrap()
        .unwrap();
    let mount = Asked {
        project: Some("shop/api".to_owned()),
        ..Asked::from(Call::Mount {
            branch: Some("work".to_owned()),
            name: None,
            writeback: false,
            allow_other: false,
            workspaces: None,
            target: None,
            force: false,
            caller: None,
        })
    };
    let mut quiet = |_| {};
    let mut events = Events::new(&mut quiet);
    let during = on_machine(&home, &mut events, &record, mount, stopped_meanwhile).unwrap();
    let mine = format!("Store shop (pid {})", std::process::id());
    assert_eq!(during, SdkValue::List(vec![SdkValue::Text(mine)]));
    // the mount over with no daemon, nothing holds it
    assert_eq!(holders(&home), nothing);
    std::fs::remove_dir_all(&home).unwrap();
}
