//! End-to-end native client over a project created by the public CLI.
use super::super::local::{new_root, provision};
use super::{directory, start, Offered};
use layerfs_home::{disk::root::home, names::ProjectRef};
use layerfs_store::backend::sqlite::installed;

#[test]
#[ignore = "fresh private NTFS root, ordinary Client for NFS, two discovery slots"]
fn public_store_restart() {
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let temp = new_root();
    let (root, original) = provision(&temp);
    let project = ProjectRef::parse("store/windows").unwrap();
    let host = home(Some(&root)).unwrap();
    let runtime = directory();
    let mut first = start(&runtime, "first", &installed(&host, &project).unwrap());
    first.home = root.clone();
    let writer = Offered::open(&first, 188, true);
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
    first.process.terminate();
    println!("CHECK public project committed CLI bytes and closed the first service");
    let mut second = start(&runtime, "restart", &installed(&host, &project).unwrap());
    second.home = root;
    let reader = Offered::open(&second, 189, false);
    assert_eq!(reader.head, head);
    reader.verify(&bytes);
    reader.drain(&second, "receipt.txt");
    reader.end(&second);
    second.process.terminate();
    println!("CHECK project authority rechecked, new daemon observed committed 70169 bytes");
}
