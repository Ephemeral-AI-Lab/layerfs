//! The host machine's daemon (no record names one): on macOS the
//! `layerfs-daemon` of the build the command runs from (`<build>/bin/`
//! beside `layerfs`), as `home get --detail` shows it; with none there it
//! is still that path, not present, and no cache is looked in (one root,
//! one build); elsewhere `home get` shows none.
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

const LAYERFS: &str = env!("CARGO_BIN_EXE_layerfs");

fn folder(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-cli-daemon-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn the_host_daemon_defaults_to_the_one_beside_the_command() {
    // a runtime: this build's `layerfs` with a `layerfs-daemon` beside it
    let runtime = folder("runtime");
    let bin = runtime.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let command = bin.join("layerfs");
    std::fs::copy(LAYERFS, &command).unwrap();
    let daemon = bin.join("layerfs-daemon");
    std::fs::write(&daemon, "a daemon of no build").unwrap();
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
    // a fresh home and an empty cache: nothing records a daemon
    let home = folder("home");
    let cache = folder("cache");
    let get = || {
        let out = Command::new(&command)
            .args(["home", "get", "--detail", "--json"])
            .env("LAYERFS_ROOT", crate::root::root_of(&home.join("h")))
            .env("XDG_CACHE_HOME", &cache)
            .env_remove("LAYERFS_BUNDLE")
            .env_remove("LAYERFS_BUILD")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        layerfs_home::json::parse(text.trim()).unwrap()
    };
    let found = get();
    let found = found.get("daemon").unwrap();
    if cfg!(target_os = "macos") {
        let beside = std::fs::canonicalize(&daemon).unwrap();
        assert_eq!(
            found.get_text("path"),
            Some(beside.display().to_string().as_str()),
            "{found:?}"
        );
        assert_eq!(found.get_text("source"), Some("default"), "{found:?}");
        assert!(found.get_bool("present"), "{found:?}");
        // with none beside the command: still that path, not present; the
        // cache is never looked in
        std::fs::remove_file(&daemon).unwrap();
        let found = get();
        let found = found.get("daemon").unwrap();
        let path = found.get_text("path").unwrap();
        assert!(!path.starts_with(&cache.display().to_string()), "{found:?}");
        assert_eq!(path, beside.display().to_string(), "{found:?}");
        assert_eq!(found.get_text("source"), Some("default"), "{found:?}");
        assert_eq!(
            found.get("present"),
            Some(&SdkValue::Bool(false)),
            "{found:?}"
        );
    } else {
        assert_eq!(found, &SdkValue::Null);
    }
    for dir in [runtime, home, cache] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}
