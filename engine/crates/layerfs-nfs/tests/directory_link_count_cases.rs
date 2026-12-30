//! Acceptance (layerfs-project#469 Step 5): the NFS attribute projection
//! (`Identity::nlink`, and the `nlink` word `fattr3` writes) reports 1 for
//! every live directory (the root included), 0 for a removed non-root
//! directory that is still referenced, and a regular file's or symlink's
//! exact namespace reference count. A separate test binary: the projected
//! value carries no child-directory count any more. The protocol-level cases
//! are in `export/directory_link_count_cases.rs`.
use layerfs_content::{
    filesystem::tree::attribute::PortableMetadata, object::inode_leaf::InodeKind,
};
use layerfs_nfs::protocol::{attributes::Identity, xdr::Writer};
use layerfs_vfs::ViewStat;

const ROOT: u64 = 71;
const IDENTITY: Identity = Identity {
    root: ROOT,
    uid: 501,
    gid: 20,
    fsid: 9,
    #[cfg(windows)]
    hide_write_bits: false,
};

fn stat(serial: u64, kind: InodeKind, namespace_refs: u64) -> ViewStat {
    ViewStat {
        serial,
        kind,
        metadata: PortableMetadata {
            mode: 0o755,
            mtime_seconds: 1,
            mtime_nanoseconds: 0,
        },
        namespace_refs,
        logical_len: 0,
    }
}
/// The `nlink` word of the encoded `fattr3`: type, mode, nlink, ...
fn encoded_nlink(value: &ViewStat) -> u32 {
    let mut out = Writer::new();
    IDENTITY.fattr3(&mut out, value, 2);
    let bytes = out.into_bytes();
    u32::from_be_bytes(bytes[8..12].try_into().unwrap())
}

#[test]
fn directory_link_count_cases_nfs_live_directories_report_one() {
    for refs in [0, 1, 2, 7, u64::MAX] {
        let root = stat(ROOT, InodeKind::Directory, refs);
        assert_eq!(IDENTITY.nlink(&root), 1, "root with {refs} references");
        assert_eq!(encoded_nlink(&root), 1, "root fattr3, {refs} references");
    }
    for serial in [1, 2, 9, ROOT + 1, u64::MAX - 1] {
        for refs in [1, 2, 3, 300, u64::MAX] {
            let dir = stat(serial, InodeKind::Directory, refs);
            assert_eq!(IDENTITY.nlink(&dir), 1, "directory {serial}, {refs}");
            assert_eq!(encoded_nlink(&dir), 1, "fattr3 {serial}, {refs}");
        }
    }
}

#[test]
fn directory_link_count_cases_nfs_removed_directory_reports_zero() {
    for serial in [1, 2, 9, ROOT + 1, u64::MAX - 1] {
        let removed = stat(serial, InodeKind::Directory, 0);
        assert_eq!(IDENTITY.nlink(&removed), 0, "removed {serial}");
        assert_eq!(encoded_nlink(&removed), 0, "fattr3 removed {serial}");
    }
}

#[test]
fn directory_link_count_cases_nfs_files_keep_exact_hard_link_count() {
    for refs in [0_u64, 1, 2, 3, 65_000, u64::from(u32::MAX)] {
        for kind in [InodeKind::RegularFile, InodeKind::Symlink] {
            let value = stat(9, kind, refs);
            assert_eq!(IDENTITY.nlink(&value), refs as u32, "{kind:?} {refs}");
            assert_eq!(encoded_nlink(&value), refs as u32, "fattr3 {kind:?}");
        }
    }
}
