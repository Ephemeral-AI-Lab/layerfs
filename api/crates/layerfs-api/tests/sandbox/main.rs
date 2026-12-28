mod environments;
mod exec_background;
mod family;
mod get_no_lease;
mod host_mode;
mod lost;
mod machines;
mod records;
mod retired_docker;
#[path = "../support/root.rs"]
mod root;
mod run_root_live;
mod second_store;
mod settle;
mod stopped_mount_get;
mod sweep_points;
mod workspace_names;

#[path = "../support/env.rs"]
mod env;
#[path = "../support/postgres_url.rs"]
mod postgres_url;
use env::env_lock;

/// The host daemon of build folder `build` (`LAYERFS_BUILD`): on macOS
/// its `bin/layerfs-daemon`, on Linux its bundle's.
pub fn daemon_in(build: &std::path::Path) -> std::path::PathBuf {
    let folder = match cfg!(target_os = "linux") {
        true => build
            .join("bundle")
            .join(format!("linux-{}", std::env::consts::ARCH)),
        false => build.join("bin"),
    };
    folder.join("layerfs-daemon")
}

/// The host daemon a call would launch in a test that starts none: an
/// empty file that cannot run (a launch fails as it did with the empty
/// recorded daemon before, 6deb7f6995), the daemon of a stand-in build
/// folder `LAYERFS_BUILD` names for the test's turn on the environment, as
/// no record names a daemon and a test binary has none beside it. A live
/// run's own `LAYERFS_BUILD` is kept. Hold the turn for the whole test.
pub fn stand_in_daemon() -> env::EnvTurn {
    let turn = env_lock();
    if std::env::var_os("LAYERFS_BUILD").is_none() {
        let build = std::env::temp_dir().join(format!("lfs-stand-in-build-{}", std::process::id()));
        let file = daemon_in(&build);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"").unwrap();
        std::env::set_var("LAYERFS_BUILD", build);
    }
    turn
}

/// The host daemon of the build folder a person named for the live tests
/// (`LAYERFS_BUILD`), read in the environment's turn, so a test's stand-in
/// ([`stand_in_daemon`]) is never taken for it.
pub fn live_daemon() -> Option<String> {
    let _turn = env_lock();
    let build = std::env::var_os("LAYERFS_BUILD")?;
    Some(
        daemon_in(std::path::Path::new(&build))
            .display()
            .to_string(),
    )
}
