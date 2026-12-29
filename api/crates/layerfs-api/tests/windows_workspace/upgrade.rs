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
#[ignore = "needs a verified previous native CLI/service pair, two slots and isolated test Store"]
fn mixed_build_refuses_without_takeover() {
    let previous_cli = selected("LAYERFS_TEST_PREVIOUS_CLI");
    let previous_service = selected("LAYERFS_TEST_PREVIOUS_DAEMON");
    let cli = selected("LAYERFS_TEST_CLI");
    let pair = |temp: &Path| {
        let dir = temp.join("before");
        fs::create_dir(&dir).unwrap();
        let service = copy_into(&previous_service, &dir, "layerfs-service.exe");
        let driver = copy_into(&previous_cli, &dir, "layerfs.exe");
        (service, driver)
    };
    let (store, temp, mut old, local) = if std::env::var_os("LAYERFS_TEST_NTFS_ROOT").is_some() {
        use super::super::local::{new_root, provision_with};
        use layerfs_home::{disk::root::home, names::ProjectRef};
        use layerfs_store::backend::sqlite::installed;
        assert!(std::env::var_os("LAYERFS_TEST_POSTGRES_URL").is_none());
        assert_eq!(
            std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
            Ok("default-ids")
        );
        let temp = directory();
        let (service, driver) = pair(&temp);
        let (root, original) = provision_with(&new_root(), &driver);
        let store = installed(
            &home(Some(&root)).unwrap(),
            &ProjectRef::parse("store/windows").unwrap(),
        )
        .unwrap();
        let mut old = start_pair(&temp, "first", &store, service, driver);
        old.home = root.clone();
        println!("CHECK previous CLI prepared the NTFS Store and project");
        (store, temp, old, Some((root, original)))
    } else {
        let (store, temp, old) = session_with("upgrade", |temp, phase, store| {
            let (service, driver) = pair(temp);
            start_pair(temp, phase, store, service, driver)
        });
        (store, temp, old, None)
    };
    let old_view = Offered::open(&old, 200, true);
    if let Some((_, initial)) = &local {
        assert_eq!(&old_view.head, initial);
    }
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

    if let Some((root, _)) = local {
        let mut current = Daemon::local(&root, temp.join("restart"), 201);
        let fresh = Offered::with_controller(&current, 201, false, current.config.clone());
        verify_current(&current, fresh, &earlier, &temp, &cli, &previous_service);
        current.process.finish().unwrap();
        super::local_live::mounts(&root, &[]);
        println!("CHECK public SDK reopened compatible history after old owner exit");
    } else {
        let mut current = start(&temp, "restart", &store);
        let fresh = Offered::open(&current, 201, false);
        verify_current(&current, fresh, &earlier, &temp, &cli, &previous_service);
        current.process.terminate();
    }
}

fn verify_current<P>(
    current: &Daemon<P>,
    fresh: Offered,
    earlier: &str,
    temp: &Path,
    cli: &Path,
    previous_service: &Path,
) {
    assert_eq!(fresh.head, earlier);
    // A matching stamp cannot vouch for missing or different bytes.
    let dir = temp.join("incomplete");
    fs::create_dir(&dir).unwrap();
    let wrong = copy_into(cli, &dir, "layerfs.exe");
    current.reject_other(
        &wrong,
        &fresh.receipt,
        &["status", &fresh.ws],
        "companion missing or unreadable",
    );
    copy_into(previous_service, &dir, "layerfs-service.exe");
    current.reject_other(
        &wrong,
        &fresh.receipt,
        &["unmount", &fresh.ws],
        "companion differs",
    );
    fresh.status(current);
    fresh.check("original.bin", Some(b"live older data"));
    fresh.check("after.bin", Some(b"still usable"));
    println!(
        "CHECK missing and different companions refused, compatible head reopened by new owner"
    );
    fresh.drain(current, "original.bin");
    fresh.end(current);
}
