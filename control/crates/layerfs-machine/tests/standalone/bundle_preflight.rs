//! Incompatible manifests are rejected before any provider start or image load.
#![cfg(feature = "machine")]
use layerfs_machine::setup::bundle;
use std::fs;

#[cfg(unix)]
#[test]
fn manifest_protocol_and_architecture_are_checked_while_legacy_is_readable() {
    // a build folder whose bundle is `bundle/linux-<arch>/`
    let build = std::env::temp_dir().join(format!("lfs-bundle-preflight-{}", std::process::id()));
    let dir = (build.join("bundle")).join(format!("linux-{}", std::env::consts::ARCH));
    fs::create_dir_all(&dir).unwrap();
    std::env::set_var("LAYERFS_BUILD", &build);
    let write = |extra: &str| {
        fs::write(
            dir.join("bundle.json"),
            format!(r#"{{"hash":"abcd"{extra}}}"#),
        )
        .unwrap()
    };
    write(",\"protocol\":2");
    assert_eq!(bundle::bundle().unwrap_err().code, "Unavailable");
    write(",\"protocol\":\"3\"");
    assert_eq!(bundle::bundle().unwrap_err().code, "Unavailable");
    write(",\"protocol\":3,\"platform\":\"linux-other\"");
    assert_eq!(bundle::bundle().unwrap_err().code, "Unsupported");
    write(&format!(
        ",\"protocol\":3,\"platform\":\"linux-{}\"",
        std::env::consts::ARCH
    ));
    assert_eq!(bundle::bundle().unwrap().hash, "abcd");
    write("");
    assert_eq!(bundle::bundle().unwrap().hash, "abcd");
    // a bundle sealed from another commit than this build's is refused;
    // a build that names no commit cannot tell, and takes it. No other
    // place is looked in, so there is no fix
    let other = "0".repeat(40);
    write(&format!(r#","source":{{"head":"{other}","dirty":false}}"#));
    match option_env!("LAYERFS_BUILD_COMMIT").filter(|c| c.len() == 40) {
        Some(ours) => {
            let refusal = bundle::bundle().unwrap_err();
            assert_eq!(refusal.code, "Unavailable");
            assert!(
                refusal.message.contains("is build 0000000000"),
                "{refusal:?}"
            );
            assert!(
                refusal.message.contains("python3 tools/linux_bundle.py"),
                "{}",
                refusal.message
            );
            assert_eq!(refusal.detail.get("fix"), None, "{refusal:?}");
            write(&format!(r#","source":{{"head":"{ours}","dirty":false}}"#));
            assert_eq!(bundle::bundle().unwrap().hash, "abcd");
        }
        None => assert_eq!(bundle::bundle().unwrap().hash, "abcd"),
    }
    assert_eq!(
        layerfs_machine::bundle_place().unwrap(),
        (dir.clone(), "env:LAYERFS_BUILD")
    );
    let cache = dir.join("cache");
    std::env::set_var("XDG_CACHE_HOME", &cache);
    let content = "e".repeat(64);
    write(&format!(",\"protocol\":3,\"image\":\"sha256:{content}\""));
    let b = bundle::bundle().unwrap();
    let kind = layerfs_machine::platform::Platform::Lima;
    assert_eq!(bundle::prepared_os_image(kind, &b).unwrap(), None);
    let platform = format!("linux-{}", std::env::consts::ARCH);
    let folder = cache
        .join("layerfs/machine-images/lima")
        .join(&platform)
        .join(&content);
    fs::create_dir_all(&folder).unwrap();
    let image = dir.join("root.img");
    let mapping = |protocol, sanitized| {
        format!(
            r#"{{"version":1,"provider":"lima","platform":"{platform}","protocol":{protocol},"image":"sha256:{content}","sanitized":{sanitized},"os_image":"{}"}}"#,
            image.display()
        )
    };
    fs::write(folder.join("current.json"), mapping(2, true)).unwrap();
    assert_eq!(
        bundle::prepared_os_image(kind, &b).unwrap_err().code,
        "Unavailable"
    );
    fs::write(folder.join("current.json"), mapping(3, false)).unwrap();
    assert_eq!(
        bundle::prepared_os_image(kind, &b).unwrap_err().code,
        "Unavailable"
    );
    fs::write(folder.join("current.json"), mapping(3, true)).unwrap();
    assert_eq!(
        bundle::prepared_os_image(kind, &b).unwrap_err().code,
        "Unsupported"
    );
    fs::write(&image, b"prepared OS").unwrap();
    assert_eq!(
        bundle::prepared_os_image(kind, &b).unwrap(),
        Some(image.to_str().unwrap().to_owned())
    );
    std::env::remove_var("XDG_CACHE_HOME");
    std::env::remove_var("LAYERFS_BUILD");
    fs::remove_dir_all(build).unwrap();
}

// A Linux bundle and the old daemon must never substitute for the Windows
// service, even when the selected build has no service installed yet.
#[cfg(windows)]
#[test]
fn a_named_windows_build_selects_only_its_service() {
    let build = std::env::temp_dir().join(format!("lfs-service-preflight-{}", std::process::id()));
    fs::create_dir(&build).unwrap();
    let bin = build.join("bin");
    let linux = build
        .join("bundle")
        .join(format!("linux-{}", std::env::consts::ARCH));
    fs::create_dir(&bin).unwrap();
    fs::create_dir_all(&linux).unwrap();
    fs::write(linux.join("bundle.json"), r#"{"hash":"abcd"}"#).unwrap();
    fs::write(linux.join("layerfs-daemon"), b"guest").unwrap();
    fs::write(bin.join("layerfs-daemon.exe"), b"old").unwrap();
    std::env::set_var(bundle::BUILD, &build);

    let service = bin.join("layerfs-service.exe");
    assert_eq!(
        bundle::host_daemon_place().unwrap(),
        (service.clone(), bundle::FROM_BUILD)
    );
    assert!(!service.try_exists().unwrap());
    fs::write(&service, b"selected").unwrap();
    assert_eq!(bundle::host_daemon().unwrap(), service);
    assert_eq!(fs::read(bin.join("layerfs-daemon.exe")).unwrap(), b"old");
}
