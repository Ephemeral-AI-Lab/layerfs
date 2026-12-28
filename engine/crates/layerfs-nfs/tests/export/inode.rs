//! #1254: a `fileid` is the kernel inode number the FUSE route shows for the
//! same serial (`layerfs_vfs::inode_number`): 1 for the root, the serial
//! plus one for any other. Every attribute, every READDIR and READDIRPLUS
//! entry, and `.` and `..` show it, so a `.git/index` written through one
//! route matches the other.
use crate::client;
use crate::rig;
use client::{Client, Entry};
use layerfs_nfs::protocol::attributes::{Identity, Status};
use std::{fs, net::TcpListener, path::PathBuf, time::Duration};

const UID: u32 = 501;
const GID: u32 = 20;

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-ino{}-{label}", std::process::id()))
}

#[test]
fn the_fileid_is_the_rule_both_kernel_routes_share() {
    for root in [1, 2, 71] {
        let identity = Identity {
            root,
            uid: UID,
            gid: GID,
            fsid: 9,
            #[cfg(windows)]
            hide_write_bits: false,
        };
        for serial in [1, 2, 3, 15, 70, 71, 72, 1 << 62, u64::MAX - 1] {
            assert_eq!(
                identity.fileid(serial).ok(),
                layerfs_vfs::inode_number(root, serial).ok(),
                "root {root}, serial {serial}"
            );
        }
        assert_eq!(identity.fileid(root), Ok(layerfs_vfs::ROOT_INODE));
        assert_eq!(identity.fileid(0), Err(Status::Stale));
        assert_eq!(identity.fileid(u64::MAX), Err(Status::ServerFault));
    }
}

#[test]
fn every_reply_shows_the_fileid_of_its_serial() {
    let base = temp("tree");
    let tree = base.join("tree");
    drop(fs::remove_dir_all(&base));
    fs::create_dir_all(tree.join("a")).unwrap();
    fs::write(tree.join("a/f"), b"f\n").unwrap();
    fs::write(tree.join("top"), b"top\n").unwrap();
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root_serial = rig.mount.root_serial();
    let fileid = |serial| layerfs_vfs::inode_number(root_serial, serial).unwrap();

    // GETATTR and LOOKUP: the root is 1, every other inode its serial + 1.
    let root = c.mnt("/");
    assert_eq!(client::serial(&root), root_serial);
    assert_eq!(c.getattr(&root).unwrap().fileid, layerfs_vfs::ROOT_INODE);
    let mut shown = vec![(b".".to_vec(), layerfs_vfs::ROOT_INODE)];
    for path in ["a", "a/f", "top"] {
        let (handle, attr) = c.walk_to(&root, path).unwrap();
        let serial = client::serial(&handle);
        assert_ne!(serial, root_serial, "{path}");
        assert_eq!(attr.fileid, serial + 1, "{path}");
        assert_eq!(attr.fileid, fileid(serial), "{path}");
        assert_eq!(c.getattr(&handle).unwrap().fileid, attr.fileid, "{path}");
        if !path.contains('/') {
            shown.push((path.as_bytes().to_vec(), attr.fileid));
        }
    }
    let (a, a_attr) = c.lookup(&root, b"a").unwrap();
    let (up, up_attr) = c.lookup(&a, b"..").unwrap();
    assert_eq!(client::serial(&up), root_serial);
    assert_eq!(up_attr.fileid, layerfs_vfs::ROOT_INODE, "LOOKUP ..");

    // READDIR and READDIRPLUS: the same numbers, `.` and `..` included; the
    // root's `..` is the root itself.
    shown.push((b"..".to_vec(), layerfs_vfs::ROOT_INODE));
    shown.sort();
    for plus in [false, true] {
        let (entries, _) = c.list(&root, 64 * 1024, plus);
        let mut listed: Vec<(Vec<u8>, u64)> = (entries.iter())
            .map(|entry: &Entry| (entry.name.clone(), entry.fileid))
            .collect();
        listed.sort();
        assert_eq!(listed, shown, "plus {plus}");
        for entry in entries.iter().filter(|entry| entry.attr.is_some()) {
            assert_eq!(entry.attr.as_ref().unwrap().fileid, entry.fileid);
        }
        let (entries, _) = c.list(&a, 64 * 1024, plus);
        let id = |name: &[u8]| {
            (entries.iter())
                .find(|entry| entry.name == name)
                .map(|entry| entry.fileid)
        };
        assert_eq!(id(b"."), Some(a_attr.fileid), "plus {plus}");
        assert_eq!(id(b".."), Some(layerfs_vfs::ROOT_INODE), "plus {plus}");
    }
    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    drop(fs::remove_dir_all(&base));
}
