//! No application launch or registration for format checks.
#![cfg(windows)]
use layerfs_shell::{Directory, Entry};
use std::{fs, io, path::Path};

#[test]
fn refuse_untrusted_roots_before_creating_a_marker() {
    let bin = std::env::current_exe().unwrap();
    // This absolute deployment path deliberately does not exist. If path
    // validation falls through, its error would instead be NotFound.
    let absent = bin.with_file_name("no-layerfs-bin-in-this-location");
    assert!(!absent.exists());
    for path in [
        r"\\localhost\share",
        r"\\?\C:\absolute",
        r"C:relative",
        r".\relative",
        r"C:\root\..\other",
    ] {
        let err = Directory::open(&absent, Path::new(path), Vec::<Entry>::new())
            .err()
            .expect("invalid base");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn explorer_withdrawal_precedes_broker_start_and_marker_creation() {
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let missing = here.join("absent-test-deployment");
    assert!(!missing.exists());
    let mut checks = 0;
    let error = Directory::explore_listing(
        &missing,
        &missing,
        fs::read_dir(&here).unwrap(),
        || {
            checks += 1;
            false
        },
        |_, _| panic!("unexpected mutation"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(checks, 1);
    assert!(!missing.exists());
}

#[test]
fn a_directory_entry_keeps_only_its_leaf_and_kind() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let rows = fs::read_dir(root)
        .unwrap()
        .map(|x| Entry::try_from(x.unwrap()).unwrap())
        .collect::<Vec<_>>();
    assert!(rows.contains(&Entry {
        name: "viewcheck.cpp".into(),
        directory: false
    }));
    assert!(rows.contains(&Entry {
        name: "support".into(),
        directory: true
    }));
}
