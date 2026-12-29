//! Each process comes from a preverified pair. No shared installation
//! files are edited. Only the test owner closes its own Workspaces.
use super::super::controller::start_pair;
use super::*;
use std::path::Path;

fn selected(key: &str) -> PathBuf {
    let path = PathBuf::from(std::env::var_os(key).unwrap());
    assert!(path.is_absolute() && path.is_file());
    path
}

fn copy_into(source: &Path, folder: &Path, name: &str) -> PathBuf {
    let path = folder.join(name);
    let mut reader = fs::File::open(source).unwrap();
    let mut writer = fs::File::create_new(&path).unwrap();
    let expected = reader.metadata().unwrap().len();
    assert_eq!(std::io::copy(&mut reader, &mut writer).unwrap(), expected);
    path
}

#[test]
#[ignore = "needs a verified previous native CLI/service pair, two slots and isolated PostgreSQL"]
fn mixed_build_refuses_without_takeover() {
    let previous_cli = selected("LAYERFS_TEST_PREVIOUS_CLI");
    let previous_service = selected("LAYERFS_TEST_PREVIOUS_DAEMON");
    let cli = selected("LAYERFS_TEST_CLI");
    let (url, schema, temp, mut old) = session_with("upgrade", |temp, phase, url, schema| {
        let dir = temp.join("before");
        fs::create_dir(&dir).unwrap();
        let service = copy_into(&previous_service, &dir, "layerfs-service.exe");
        let driver = copy_into(&previous_cli, &dir, "layerfs.exe");
        start_pair(temp, phase, url, schema, service, driver)
    });
    let old_view = Offered::open(&old, 200, true);
    old_view.write("original.bin", b"live older data");
    old_view.check("original.bin", Some(b"live older data"));
    // Same authority and live instance. Newer callers must stop at Hello.
    old.reject_other(
        &cli,
        &old_view.receipt,
        &["unmount", &old_view.ws],
        "stamp differs",
    );
    let with_old_service = copy_into(&cli, &temp.join("before"), "newer-controller.exe");
    old.reject_other(
        &with_old_service,
        &old_view.receipt,
        &["status", &old_view.ws],
        "stamp differs",
    );
    old_view.status(&old);
    old_view.write("after.bin", b"still usable");
    old_view.check("original.bin", Some(b"live older data"));
    old_view.check("after.bin", Some(b"still usable"));
    println!("CHECK mixed controller refused, old owner still wrote and read exact bytes");
    old_view.drain(&old, "original.bin");
    let earlier = old_view.publish(&old);
    old_view.end(&old);
    old.process.terminate();

    let mut current = start(&temp, "restart", &url, &schema);
    let fresh = Offered::open(&current, 201, false);
    assert_eq!(fresh.head, earlier);
    // A matching stamp cannot vouch for missing or different bytes.
    let dir = temp.join("incomplete");
    fs::create_dir(&dir).unwrap();
    let wrong = copy_into(&cli, &dir, "layerfs.exe");
    current.reject_other(
        &wrong,
        &fresh.receipt,
        &["status", &fresh.ws],
        "companion missing or unreadable",
    );
    copy_into(&previous_service, &dir, "layerfs-service.exe");
    current.reject_other(
        &wrong,
        &fresh.receipt,
        &["unmount", &fresh.ws],
        "companion differs",
    );
    fresh.status(&current);
    fresh.check("original.bin", Some(b"live older data"));
    fresh.check("after.bin", Some(b"still usable"));
    println!(
        "CHECK missing and different companions refused, compatible head reopened by new owner"
    );
    fresh.drain(&current, "original.bin");
    fresh.end(&current);
    current.process.terminate();
}
