//! #1254: one file shows the same stat data through FUSE and through NFS as
//! git's index compares it (inode number, mode, owner, size, modification
//! and change times; git leaves the device out by default), so an index
//! written through one kernel route stays clean through the other.
use layerfs_content::{
    filesystem::tree::attribute::PortableMetadata, object::inode_leaf::InodeKind,
};
use layerfs_fuse::attributes::Identity as Fuse;
use layerfs_nfs::protocol::{
    attributes::Identity as Nfs,
    xdr::{Reader, Writer},
};
use layerfs_vfs::ViewStat;
use std::time::{SystemTime, UNIX_EPOCH};

/// What git's index records of one file (`struct stat_data`), less the
/// device.
#[derive(Debug, Eq, PartialEq)]
struct Indexed {
    ino: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    size: u64,
    mtime: (u64, u32),
    ctime: (u64, u32),
}

const REGULAR: u32 = 0o100_000;
const DIRECTORY: u32 = 0o040_000;
const SYMLINK: u32 = 0o120_000;

fn through_fuse(identity: Fuse, value: &ViewStat) -> Indexed {
    let attr = identity.attributes(value).unwrap();
    let time = |at: SystemTime| {
        let since = at.duration_since(UNIX_EPOCH).unwrap();
        (since.as_secs(), since.subsec_nanos())
    };
    // The daemon does not depend on fuser: its file type by name.
    let kind = match format!("{:?}", attr.kind).as_str() {
        "RegularFile" => REGULAR,
        "Directory" => DIRECTORY,
        "Symlink" => SYMLINK,
        other => panic!("{other}"),
    };
    Indexed {
        ino: attr.ino.0,
        mode: kind | u32::from(attr.perm),
        uid: attr.uid,
        gid: attr.gid,
        size: attr.size,
        mtime: time(attr.mtime),
        ctime: time(attr.ctime),
    }
}

fn through_nfs(identity: Nfs, value: &ViewStat) -> Indexed {
    let mut out = Writer::new();
    identity.post_op(&mut out, value);
    let bytes = out.into_bytes();
    let mut reader = Reader::new(&bytes);
    assert!(reader.bool().unwrap(), "attributes present");
    let kind = match reader.u32().unwrap() {
        1 => REGULAR,
        2 => DIRECTORY,
        5 => SYMLINK,
        other => panic!("ftype3 {other}"),
    };
    let mode = reader.u32().unwrap();
    let _nlink = reader.u32().unwrap();
    let (uid, gid) = (reader.u32().unwrap(), reader.u32().unwrap());
    let size = reader.u64().unwrap();
    let _used = reader.u64().unwrap();
    let _rdev = (reader.u32().unwrap(), reader.u32().unwrap());
    let _fsid = reader.u64().unwrap();
    let ino = reader.u64().unwrap();
    let mut time = || (u64::from(reader.u32().unwrap()), reader.u32().unwrap());
    let _atime = time();
    let mtime = time();
    let ctime = time();
    Indexed {
        ino,
        mode: kind | mode,
        uid,
        gid,
        size,
        mtime,
        ctime,
    }
}

#[test]
fn a_file_shows_the_same_index_stat_data_through_both_routes() {
    let stat = |serial, kind, mode| ViewStat {
        serial,
        kind,
        metadata: PortableMetadata {
            mode,
            mtime_seconds: 1_797_113_161,
            mtime_nanoseconds: 148_843_497,
        },
        namespace_refs: 1,
        logical_len: 4_096,
        subdirs: 0,
    };
    for root in [1, 71] {
        let fuse = Fuse {
            root,
            uid: 501,
            gid: 20,
        };
        let nfs = Nfs {
            root,
            uid: 501,
            gid: 20,
            fsid: 436_207_690,
            fileid_offset: 0,
        };
        for value in [
            stat(root, InodeKind::Directory, 0o755),
            stat(15, InodeKind::RegularFile, 0o644),
            stat(16, InodeKind::RegularFile, 0o755),
            stat(70, InodeKind::Directory, 0o755),
            stat(72, InodeKind::Symlink, 0o777),
            stat(1 << 62, InodeKind::RegularFile, 0o600),
        ] {
            let seen = through_fuse(fuse, &value);
            assert_eq!(seen, through_nfs(nfs, &value), "root {root}: {value:?}");
            let expected = if value.serial == root {
                1
            } else {
                value.serial + 1
            };
            assert_eq!(seen.ino, expected, "root {root}: {value:?}");
        }
    }
}
