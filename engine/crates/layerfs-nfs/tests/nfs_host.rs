//! Host policy. The export and apple_double targets run their portable tests directly.
use layerfs_nfs::ExportConfig;

#[test]
fn export_defaults_treat_dot_underscore_as_branch_data_on_windows() {
    let mut config = ExportConfig::writable("/case".to_owned(), 501, 20);
    assert!(!config.read_only);
    assert_eq!(config.refuse_apple_double, cfg!(unix));
    assert!(config.companion_spill_dir.is_none());
    config.check_host().unwrap();
    config.read_only = true;
    config.check_host().unwrap();
}

#[cfg(windows)]
#[test]
fn reject_apple_double_and_spill_paths_for_either_access_mode() {
    for read_only in [false, true] {
        let mut config = ExportConfig::writable("/case".to_owned(), 501, 20);
        config.read_only = read_only;
        for (companions, spill) in [(true, false), (false, true), (true, true)] {
            config.refuse_apple_double = companions;
            config.companion_spill_dir = spill.then(|| "not-owned-by-the-export".into());
            let error = config.check_host().unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
            assert!(!error.to_string().contains("not-owned-by-the-export"));
        }
    }
}

#[cfg(unix)]
#[test]
fn unix_keeps_its_apple_double_configuration() {
    let mut config = ExportConfig::writable("/case".to_owned(), 501, 20);
    config.companion_spill_dir = Some("private-test-spill".into());
    config.check_host().unwrap();
}

#[cfg(windows)]
#[test]
fn rejected_spill_directory_remains_in_the_callers_custody() {
    let dir = std::env::temp_dir().join(format!("nfs-host-spill-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let sentinel = dir.join("owner.txt");
    std::fs::write(&sentinel, b"not export state").unwrap();
    let mut config = ExportConfig::writable("/case".to_owned(), 501, 20);
    config.companion_spill_dir = Some(dir.clone());
    for read_only in [false, true] {
        config.read_only = read_only;
        assert_eq!(
            config.check_host().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"not export state");
    }
    std::fs::remove_file(sentinel).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
