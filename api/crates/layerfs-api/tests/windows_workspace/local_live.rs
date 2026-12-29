//! End-to-end native client over a project created by the public CLI.
use super::super::local::{new_root, provision};
use super::{directory, Daemon, Offered};
use layerfs_api::WindowsNfsSession;
use std::{net::Ipv4Addr, path::Path, time::Duration};

fn reject(root: &Path, state: &Path) {
    let refusal = WindowsNfsSession::start(root, "store/windows", state)
        .err()
        .expect("invalid path");
    assert_eq!(refusal.code, "InvalidInput");
}

#[test]
#[ignore = "fresh private NTFS root, ordinary Client for NFS, two discovery slots"]
fn public_store_restart() {
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let temp = new_root();
    let (root, original) = provision(&temp);
    let runtime = directory();
    let retained = runtime.join("existing.guard");
    std::fs::write(&retained, b"already there").unwrap();
    reject(&root, &runtime.join("existing"));
    assert_eq!(std::fs::read(retained).unwrap(), b"already there");
    assert!(!runtime.join("existing").exists());
    for bad in [
        r"child\..\first",
        "NUL",
        "unused-mounts",
        "first:alt",
        "first.",
        "first ",
    ] {
        reject(&root, &runtime.join(bad));
    }
    reject(&root, &root.join("home").join("bad"));
    assert!(!root.join("home").join("bad").exists());
    let mut first = Daemon::local(&root, runtime.join("first"), 188);
    for bad in [
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(192, 0, 2, 1),
        Ipv4Addr::new(127, 0, 1, 255),
    ] {
        assert_eq!(
            first.process.controller(bad).unwrap_err().code,
            "InvalidInput"
        );
    }
    let instance = first.config.get_text("instance").unwrap().to_owned();
    // The idle watcher must not close between controller calls.
    std::thread::sleep(Duration::from_millis(1250));
    let writer = Offered::with_controller(&first, 188, true, first.config.clone());
    assert_eq!(writer.head, original);
    let bytes: Vec<u8> = (0..70169).map(|i| ((i * 31 + 73) % 251) as u8).collect();
    writer.write("receipt.txt", &bytes);
    writer.verify(&bytes);
    let names = std::fs::read_dir(&writer.root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(names, vec![std::ffi::OsString::from("receipt.txt")]);
    writer.drain(&first, "receipt.txt");
    let head = writer.publish(&first);
    assert_ne!(head, original);
    writer.end(&first);
    first.process.finish().unwrap();
    assert_eq!(first.process.finish().unwrap_err().code, "InvalidInput");
    assert!(first.process.controller(super::address(188)).is_err());
    assert!(writer.backing(&first).is_file());
    reject(&root, &first.state);
    println!("CHECK public project committed CLI bytes and closed the first service");
    let mut second = Daemon::local(&root, runtime.join("restart"), 189);
    assert_ne!(second.config.get_text("instance").unwrap(), instance);
    let reader = Offered::with_controller(&second, 189, false, second.config.clone());
    assert_eq!(reader.head, head);
    reader.verify(&bytes);
    reader.drain(&second, "receipt.txt");
    reader.end(&second);
    second.process.finish().unwrap();
    assert!(reader.backing(&second).is_file());
    println!("CHECK public SDK started and confirmed two guarded service exits");
    println!("CHECK project authority rechecked, new daemon observed committed 70169 bytes");
}

/// Withhold an actual authenticated reply. Never send a second unmount,
/// infer a discard, or infer the answer from a later idle process exit.
#[test]
#[ignore = "private NTFS root, Windows NFS, two loopback slots"]
fn missing_terminal_reply() {
    use layerfs_protocol::daemon::{Call, Reply, Request, UnmountControl};
    use layerfs_sandbox::{route::daemon::refusal::failure, WorkspaceApi};
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let (root, original) = provision(&new_root());
    let runtime = directory();
    let mut first = Daemon::local(&root, runtime.join("first"), 190);
    let mut writer = Offered::with_controller(&first, 190, true, first.config.clone());
    assert_eq!(writer.head, original);
    let file = "receipt.txt";
    writer.write(file, b"initial");
    let (mut channel, token) = writer.control();
    let error = WorkspaceApi::from_control(&mut channel)
        .force_unmount(token, false)
        .unwrap_err();
    assert_eq!(failure(error).code, "Busy");
    assert!(matches!(
        channel.call(Request::EndSession),
        Ok(Reply::SessionEnded)
    ));
    writer.check(file, Some(b"initial"));
    let data = b"survived forced refusal and missing terminal reply";
    {
        use std::io::Write;
        let mut handle = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(writer.root.join(file))
            .unwrap();
        handle.write_all(data).unwrap();
        handle.sync_all().unwrap();
    }
    writer.verify(data);
    let head = writer.online(&first, &[file], "one terminal attempt");
    println!("CHECK force refused Busy, same Windows export wrote and committed");
    writer.drain(&first, file);
    let (channel, token) = writer.control();
    let mut connection = channel.into_connection();
    let record = Call {
        id: 2,
        request: Request::Unmount(UnmountControl {
            token,
            discard: false,
        }),
    }
    .encode()
    .unwrap();
    connection.send.send(&record).unwrap();
    drop(connection);
    println!("CHECK terminal reply missing, outcome unknown, no replay");
    first.process.finish().unwrap();
    assert!(writer.backing(&first).is_file());
    println!("CHECK idle exit independently confirmed, NOT_CLEANED overlay retained");
    let mut other = Daemon::local(&root, runtime.join("restart"), 191);
    let reader = Offered::with_controller(&other, 191, false, other.config.clone());
    assert_eq!(reader.head, head);
    reader.verify(data);
    reader.drain(&other, file);
    reader.end(&other);
    other.process.finish().unwrap();
    println!("CHECK new process read published bytes after lost unmount answer");
}
