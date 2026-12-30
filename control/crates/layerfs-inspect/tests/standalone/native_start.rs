//! A native Sandbox start that failed with the host machine's daemon of
//! another build says so in words: the daemon is the one of the build the
//! CLI sits in, so that build folder has to hold this build's daemon; the
//! fix is the home doctor (UI pass 1 FAIL 1: an old daemon could not open
//! a Store this build made). No record chooses the daemon: an older home's
//! recorded one is ignored. One test, since it sets `LAYERFS_BUILD` for
//! the whole process.
use layerfs_home::disk::{paths, write_entity};
use layerfs_home::names::HOST_MACHINE;
use layerfs_inspect::home::get::{native_start, native_start_of, Build, HostDaemon};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::{Path, PathBuf};

const OURS: &str = "1111111111111111111111111111111111111111";
const THEIRS: &str = "2222222222222222222222222222222222222222";
#[cfg(windows)]
const PROGRAM: &str = "layerfs-service.exe";
#[cfg(not(windows))]
const PROGRAM: &str = "layerfs-daemon";

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-native-start-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn daemon(path: &Path, commit: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!("bin layerfs-build-identity:{commit}:clean bin"),
    )
    .unwrap();
}

fn failed_start(daemon: &Path) -> SdkRefusal {
    SdkRefusal {
        code: "Failed".to_owned(),
        message: "Sandbox t1 did not start: it stopped before its daemon said it was listening: \
                  local daemon exited before its listener line"
            .to_owned(),
        detail: SdkValue::map([
            ("daemon", SdkValue::text(daemon.display().to_string())),
            ("fix", SdkValue::text("layerfs machine doctor native")),
        ]),
    }
}

#[test]
fn a_native_start_with_a_daemon_of_another_build_names_both_builds_and_the_fix() {
    let home = folder("home");
    let build = Build {
        commit: Some(OURS),
        dirty: false,
    };
    // the daemon of the build folder (here named by LAYERFS_BUILD, as a
    // test binary has no daemon beside it), in bin/ or the Linux bundle
    let build_folder = home.join("build");
    let beside = match cfg!(target_os = "linux") {
        true => build_folder
            .join("bundle")
            .join(format!("linux-{}", std::env::consts::ARCH)),
        false => build_folder.join("bin"),
    }
    .join(PROGRAM);
    std::env::set_var("LAYERFS_BUILD", &build_folder);
    #[cfg(windows)]
    {
        // A valid marker under the previous name cannot satisfy discovery.
        daemon(&beside.with_file_name("layerfs-daemon.exe"), OURS);
        let absent = HostDaemon::of().unwrap();
        assert_eq!(absent.path, beside);
        assert!(!absent.present && absent.stamp.is_none());
        assert!(absent.missing().contains("`layerfs-service.exe`"));
    }
    daemon(&beside, THEIRS);
    // an older home's record that names another daemon: ignored
    let pinned = home.join("old").join("layerfs-daemon");
    daemon(&pinned, OURS);
    let record = paths::machine_record(&home, HOST_MACHINE);
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    write_entity(
        &record,
        &SdkValue::map([
            ("name", SdkValue::text(HOST_MACHINE)),
            ("platform", SdkValue::text("host")),
            ("daemon", SdkValue::text(pinned.display().to_string())),
        ]),
    )
    .unwrap();

    // a start of the build folder's daemon of another build: both builds,
    // where the daemon has to come from, and the home doctor
    let said = native_start(build, failed_start(&beside));
    assert_eq!(said.code, "Failed");
    assert!(
        said.message.starts_with("Sandbox t1 did not start"),
        "{said:?}"
    );
    assert!(
        said.message.contains(&format!(
            "daemon {} was built from 22222222, this build from 11111111",
            beside.display()
        )),
        "{said:?}"
    );
    assert!(
        said.message.contains(&format!(
            "that build folder has to hold this build's `{PROGRAM}`"
        )),
        "{said:?}"
    );
    assert!(!said.message.contains("--daemon"), "{said:?}");
    assert!(!said.message.contains('{'), "no Debug text: {said:?}");
    assert_eq!(said.detail.get_text("fix"), Some("layerfs home doctor"));
    // the recorded daemon is not the host machine's: a start of it is left
    let recorded = native_start(build, failed_start(&pinned));
    assert_eq!(recorded.message, failed_start(&pinned).message);
    std::env::remove_var("LAYERFS_BUILD");

    // the same reading for a daemon found beside a CLI (`HostDaemon::at`)
    let found = HostDaemon::at(beside.clone(), "default");
    let said = native_start_of(&found, build, failed_start(&beside));
    assert_eq!(said.detail.get_text("fix"), Some("layerfs home doctor"));

    // a daemon that names no build is not this build
    std::fs::write(&beside, "bin with no marker").unwrap();
    let found = HostDaemon::at(beside.clone(), "default");
    let said = native_start_of(&found, build, failed_start(&beside));
    assert!(
        said.message.contains(&format!(
            "daemon {} names no build: it is not this build (11111111)",
            beside.display()
        )),
        "{said:?}"
    );

    // a daemon of this build, or a start of another daemon, is left as it is
    daemon(&beside, OURS);
    let found = HostDaemon::at(beside.clone(), "default");
    let same = native_start_of(&found, build, failed_start(&beside));
    assert_eq!(same.message, failed_start(&beside).message);
    assert_eq!(
        same.detail.get_text("fix"),
        Some("layerfs machine doctor native")
    );
    daemon(&beside, THEIRS);
    let found = HostDaemon::at(beside.clone(), "default");
    let other = native_start_of(&found, build, failed_start(&home.join("elsewhere")));
    assert_eq!(other.message, failed_start(&beside).message);
    // a refusal that names no daemon (no start failed) comes back as it is
    let plain = SdkRefusal {
        code: "InvalidInput".to_owned(),
        message: "a Sandbox name is a plain name".to_owned(),
        detail: SdkValue::Null,
    };
    let kept = native_start_of(&found, build, plain);
    assert_eq!(kept.code, "InvalidInput");
    assert_eq!(kept.message, "a Sandbox name is a plain name");
    assert_eq!(kept.detail, SdkValue::Null);

    let _ = std::fs::remove_dir_all(&home);
}
