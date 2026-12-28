//! `home.get`'s build comparison: a Linux bundle and a daemon match the
//! calling build only when their commits are equal and both trees were
//! clean; a different commit is a mismatch (the home doctor reports it; the
//! answer carries no warning list since the call surface 2.0), and anything
//! it cannot tell is null. One test, since it sets `LAYERFS_BUILD` for the
//! whole process.
use layerfs_inspect::home::get::{get, stamp, Build, With, BUILD_MARKER};
use layerfs_protocol::sdk::SdkValue;
use std::path::PathBuf;

const OURS: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const THEIRS: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-home-get-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn bundle_commits_match_mismatch_or_cannot_tell() {
    let home = folder("home");
    // a build folder: its bundle is `bundle/linux-<arch>/`
    let build = folder("build");
    let bundle = (build.join("bundle")).join(format!("linux-{}", std::env::consts::ARCH));
    std::fs::create_dir_all(&bundle).unwrap();
    std::env::set_var("LAYERFS_BUILD", &build);
    let clean = Build {
        commit: Some(OURS),
        dirty: false,
    };

    let got = get(&home, clean, With::default()).unwrap();
    let b = got.get("bundle").unwrap();
    assert_eq!(b.get_text("source"), Some("env:LAYERFS_BUILD"));
    assert_eq!(b.get("present"), Some(&SdkValue::Bool(false)));
    assert_eq!(b.get("matches"), Some(&SdkValue::Null));
    assert!(b.get_text("path").is_some() && b.get("dir").is_none());
    assert!(got.get("warnings").is_none());

    #[cfg(windows)]
    {
        let bin = build.join("bin");
        let exe = bin.join("layerfs-service.exe");
        let daemon = got.get("daemon").unwrap();
        assert_eq!(daemon.get_text("path"), exe.to_str());
        assert_eq!(daemon.get_text("source"), Some("env:LAYERFS_BUILD"));
        assert_eq!(daemon.get("present"), Some(&SdkValue::Bool(false)));
        std::fs::create_dir(&bin).unwrap();
        let marker = |commit: &str| format!("layerfs-build-identity:{commit}:clean");
        std::fs::write(bin.join("layerfs-daemon.exe"), marker(THEIRS)).unwrap();
        std::fs::write(&exe, marker(OURS)).unwrap();
        let both = get(&home, clean, With::default()).unwrap();
        let daemon = both.get("daemon").unwrap();
        assert_eq!(daemon.get_text("path"), exe.to_str());
        assert_eq!(daemon.get("present"), Some(&SdkValue::Bool(true)));
        assert_eq!(daemon.get_text("commit"), Some(OURS));
        assert_eq!(daemon.get("matches"), Some(&SdkValue::Bool(true)));
    }

    let manifest = |head: &str, dirty: bool| {
        std::fs::write(
            bundle.join("bundle.json"),
            format!(r#"{{"source":{{"head":"{head}","dirty":{dirty},"sha256":"00"}}}}"#),
        )
        .unwrap()
    };
    manifest(THEIRS, false);
    let got = get(&home, clean, With::default()).unwrap();
    let b = got.get("bundle").unwrap();
    assert_eq!(b.get("present"), Some(&SdkValue::Bool(true)));
    assert_eq!(b.get_text("commit"), Some(THEIRS));
    assert_eq!(b.get("matches"), Some(&SdkValue::Bool(false)));

    manifest(OURS, false);
    let got = get(&home, clean, With::default()).unwrap();
    assert_eq!(
        got.get("bundle").unwrap().get("matches"),
        Some(&SdkValue::Bool(true))
    );

    // a dirty tree on either side cannot be told apart
    manifest(OURS, true);
    let got = get(&home, clean, With::default()).unwrap();
    assert_eq!(
        got.get("bundle").unwrap().get("matches"),
        Some(&SdkValue::Null)
    );
    manifest(OURS, false);
    let got = get(
        &home,
        Build {
            commit: Some(OURS),
            dirty: true,
        },
        With::default(),
    )
    .unwrap();
    assert_eq!(
        got.get("bundle").unwrap().get("matches"),
        Some(&SdkValue::Null)
    );
    // a build without a commit cannot tell either
    let got = get(
        &home,
        Build {
            commit: None,
            dirty: false,
        },
        With::default(),
    )
    .unwrap();
    assert_eq!(
        got.get("bundle").unwrap().get("matches"),
        Some(&SdkValue::Null)
    );

    std::env::remove_var("LAYERFS_BUILD");
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&build);
}

#[test]
fn a_binary_names_its_build_after_the_marker() {
    let with = |rest: &str| {
        let mut bytes = b"\x7fELF padding ".to_vec();
        bytes.extend_from_slice(BUILD_MARKER);
        bytes.extend_from_slice(rest.as_bytes());
        bytes.extend_from_slice(b" more");
        bytes
    };
    assert_eq!(
        stamp(&with(&format!("{OURS}:clean"))),
        Some((OURS.to_owned(), false))
    );
    assert_eq!(
        stamp(&with(&format!("{OURS}:dirty"))),
        Some((OURS.to_owned(), true))
    );
    assert_eq!(stamp(&with("unknown")), None);
    assert_eq!(stamp(b"no marker here"), None);
}

/// `--with tree` (layerfs-project#227 §3.1): null while the home is not
/// ready; then the home's lists, each node keyed by its kind and carrying
/// its `id`, the built-in machines among them.
#[cfg(unix)]
#[test]
fn the_tree_section_is_the_home_s_full_tree() {
    let home = folder("tree");
    let with = With {
        platforms: false,
        tree: true,
    };
    let missing = home.join("none");
    let got = get(&missing, Build::default(), with).unwrap();
    assert_eq!(got.get("tree"), Some(&SdkValue::Null));
    layerfs_home::disk::ensure(&home).unwrap();
    let got = get(&home, Build::default(), with).unwrap();
    let tree = got.get("tree").unwrap();
    let SdkValue::Map(fields) = tree else {
        panic!("{tree:?}")
    };
    let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, ["machines", "stores", "buckets"]);
    let Some(SdkValue::List(machines)) = tree.get("machines") else {
        panic!("{tree:?}")
    };
    let docker = (machines.iter())
        .find(|machine| machine.get_text("machine") == Some("docker"))
        .unwrap_or_else(|| panic!("{machines:?}"));
    assert_eq!(docker.get_text("id"), Some("machine:docker"));
    let Some(SdkValue::List(workers)) = docker.get("workers") else {
        panic!("{docker:?}")
    };
    assert_eq!(workers[0].get_text("id"), Some("worker:docker"));
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(windows)]
#[test]
fn asking_for_a_worker_tree_is_refused_before_creating_a_home() {
    let missing = std::env::temp_dir().join(format!("tree-missing-{}", std::process::id()));
    assert!(!missing.exists());
    let with = With {
        platforms: false,
        tree: true,
    };
    let error = get(&missing, Build::default(), with).unwrap_err();
    assert_eq!(error.code, "Unsupported");
    assert_eq!(
        error.message,
        "Windows home inspection cannot query a worker's Sandbox tree"
    );
    assert!(!missing.exists());
}
