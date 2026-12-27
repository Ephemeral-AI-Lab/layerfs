//! A typed public launch is the only entry to the native Windows daemon.
#![cfg(windows)]
#![forbid(unsafe_code)]
use layerfs_daemon::windows::{Mount, MountOptions, Origin};

fn fresh() -> Mount<'static> {
    Mount {
        id: "team/game",
        branch: "feature",
        name: "my-test",
        path: r"C:\test folder",
        options: MountOptions::default(),
        origin: Origin::Fresh,
    }
}
#[test]
fn launch_never_silently_changes_recovery_mode() {
    for origin in [
        Origin::Fresh,
        Origin::Checkpoint("id"),
        Origin::Pending("nonce"),
        Origin::Committed {
            tag: "v2",
            nonce: "nonce",
        },
    ] {
        let mut request = Mount { origin, ..fresh() };
        let args = request.arguments(r"C:\private").unwrap();
        let (dir, mount) = Mount::parse(&args).unwrap();
        assert_eq!(dir, r"C:\private");
        assert_eq!(mount.id, request.id);
        assert_eq!(mount.branch, request.branch);
        assert_eq!(mount.origin, origin);
        assert_eq!(mount.path, request.path);
        assert_eq!(mount.name, request.name);
        assert!(mount.options.auto_checkpoint.is_none());
        request.options.auto_checkpoint = std::num::NonZeroU32::new(1);
        assert_eq!(
            request.arguments("ignored").is_ok(),
            origin == Origin::Fresh
        );
    }
    for words in [
        vec!["--pending"],
        vec!["--checkpoint", "id", "--auto-checkpoint", "1"],
        vec!["--committed", "v3i", "nonce"],
        vec!["--auto-checkpoint", "0"],
    ] {
        let mut args = fresh().arguments(r"C:\private").unwrap();
        args.extend(words.into_iter().map(String::from));
        assert!(Mount::parse(&args).is_err());
    }
}
#[test]
fn network_drive_and_timer_survive_pairing() {
    let mut request = fresh();
    request.options = MountOptions {
        network: true,
        fold: true,
        auto_checkpoint: std::num::NonZeroU32::new(3),
    };
    assert!(request.arguments("home").is_err());
    request.path = "R:";
    let mut args = request.arguments("home").unwrap();
    let (_, decoded) = Mount::parse(&args).unwrap();
    assert_eq!(decoded.options.tag(), "v3ni");
    assert_eq!(decoded.options.auto_checkpoint.unwrap().get(), 3);
    args[0] = "--winfsp-v0".into();
    assert!(Mount::parse(&args).is_err());
}
