use fuser::{Errno, FileType, INodeNo};
use layerfs_content::{
    filesystem::tree::attribute::PortableMetadata, object::inode_leaf::InodeKind,
};
use layerfs_fuse::attributes::Identity;
use layerfs_vfs::ViewStat;
use std::time::{Duration, UNIX_EPOCH};

#[test]
fn root_projection_is_bijective_and_does_not_assume_serial_one() {
    let identity = Identity {
        root: 71,
        uid: 501,
        gid: 20,
    };
    assert_eq!(identity.inode(71).unwrap(), INodeNo(1));
    for serial in [1, 2, 70, 71, 72, u64::MAX - 1] {
        assert_eq!(
            identity.serial(identity.inode(serial).unwrap()).unwrap(),
            serial
        );
    }
    assert_eq!(identity.serial(INodeNo(0)), Err(Errno::ESTALE));
    assert_eq!(identity.serial(INodeNo(72)), Err(Errno::ESTALE));
    assert_eq!(identity.inode(0), Err(Errno::ESTALE));
    assert_eq!(identity.inode(u64::MAX), Err(Errno::EOVERFLOW));
}
#[test]
fn attributes_preserve_signed_fraction_identity_mode_and_link_count() {
    let identity = Identity {
        root: 71,
        uid: 501,
        gid: 20,
    };
    let mut value = ViewStat {
        serial: 9,
        kind: InodeKind::RegularFile,
        metadata: PortableMetadata {
            mode: 0o751,
            mtime_seconds: -2,
            mtime_nanoseconds: 750_000_000,
        },
        namespace_refs: 3,
        logical_len: 513,
    };
    let attr = identity.attributes(&value).unwrap();
    assert_eq!(attr.ino, INodeNo(10));
    assert_eq!(
        (attr.uid, attr.gid, attr.perm, attr.nlink),
        (501, 20, 0o751, 3)
    );
    assert_eq!((attr.size, attr.blocks, attr.blksize), (513, 2, 4096));
    assert_eq!(attr.mtime, UNIX_EPOCH - Duration::new(1, 250_000_000));
    assert_eq!(attr.atime, attr.mtime);
    assert_eq!(attr.ctime, attr.mtime);
    // Only a file that is about to be written suggests a larger buffer: a
    // program that seeks fills its whole buffer each time.
    value.logical_len = 0;
    let empty = identity.attributes(&value).unwrap();
    assert_eq!((empty.size, empty.blocks, empty.blksize), (0, 0, 65_536));
    // Every live directory reports nlink = 1, and its namespace reference
    // count is ignored except that 0 on a non-root directory means removed.
    value.kind = InodeKind::Directory;
    value.namespace_refs = u64::MAX;
    let attr = identity.attributes(&value).unwrap();
    assert_eq!((attr.kind, attr.nlink), (FileType::Directory, 1));
    // glibc allocates a directory's suggestion for each `opendir`: one page.
    assert_eq!(attr.blksize, 4096);
    value.namespace_refs = 1;
    assert_eq!(identity.attributes(&value).unwrap().nlink, 1);
    value.namespace_refs = u64::MAX;
    value.kind = InodeKind::RegularFile;
    assert_eq!(identity.attributes(&value), Err(Errno::EOVERFLOW));
    value.namespace_refs = 1;
    value.metadata.mtime_nanoseconds = 1_000_000_000;
    assert_eq!(identity.attributes(&value), Err(Errno::EOVERFLOW));
}
#[test]
fn a_live_directory_reports_one_link_and_none_once_removed() {
    let identity = Identity {
        root: 71,
        uid: 501,
        gid: 20,
    };
    let directory = |serial, namespace_refs| ViewStat {
        serial,
        kind: InodeKind::Directory,
        metadata: PortableMetadata {
            mode: 0o755,
            mtime_seconds: 1,
            mtime_nanoseconds: 0,
        },
        namespace_refs,
        logical_len: 0,
    };
    let links = |value: &ViewStat| identity.attributes(value).map(|attr| attr.nlink);
    // Every live non-root directory reports 1.
    assert_eq!(links(&directory(9, 1)), Ok(1));
    assert_eq!(links(&directory(9, 5)), Ok(1));
    // A removed non-root directory that is still referenced reports 0.
    assert_eq!(links(&directory(9, 0)), Ok(0));
    // The root has no namespace reference by canonical grammar and is never
    // removed: it always reports 1.
    assert_eq!(links(&directory(71, 0)), Ok(1));
    assert_eq!(links(&directory(71, 1)), Ok(1));
    // A regular file or symlink reports its namespace reference count.
    let mut file = directory(9, 3);
    file.kind = InodeKind::RegularFile;
    assert_eq!(links(&file), Ok(3));
    file.namespace_refs = u64::from(u32::MAX);
    assert_eq!(links(&file), Ok(u32::MAX));
    file.namespace_refs = u64::from(u32::MAX) + 1;
    assert_eq!(links(&file), Err(Errno::EOVERFLOW));
    file.kind = InodeKind::Symlink;
    file.namespace_refs = 1;
    assert_eq!(links(&file), Ok(1));
}
