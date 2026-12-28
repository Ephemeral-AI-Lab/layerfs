//! Acceptance (layerfs-project#469 Step 5): the FUSE attribute projection
//! reports `nlink == 1` for every live directory (the root included, whatever
//! its namespace reference count), `0` for a removed non-root directory that
//! is still referenced, and a regular file's or symlink's exact namespace
//! reference count. A separate test binary: the projected value carries no
//! child-directory count any more.
#![cfg(target_os = "linux")]
use fuser::{Errno, FileType};
use layerfs_content::{
    filesystem::tree::attribute::PortableMetadata, object::inode_leaf::InodeKind,
};
use layerfs_fuse::attributes::Identity;
use layerfs_vfs::ViewStat;

const ROOT: u64 = 71;

fn identity() -> Identity {
    Identity {
        root: ROOT,
        uid: 501,
        gid: 20,
    }
}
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
fn links(value: &ViewStat) -> Result<(FileType, u32), Errno> {
    identity()
        .attributes(value)
        .map(|attr| (attr.kind, attr.nlink))
}

#[test]
fn directory_link_count_cases_fuse_live_directories_report_one() {
    // The root has no namespace reference by grammar; any count still says 1.
    for refs in [0, 1, 2, 7, u64::from(u32::MAX), u64::MAX] {
        assert_eq!(
            links(&stat(ROOT, InodeKind::Directory, refs)),
            Ok((FileType::Directory, 1)),
            "root with {refs} namespace references"
        );
    }
    // Any live non-root directory: one name, or a count that once meant
    // subdirectories, or an overflowing count: always exactly 1, never 2.
    for serial in [1, 2, 9, ROOT - 1, ROOT + 1, u64::MAX - 1] {
        for refs in [1, 2, 3, 300, u64::from(u32::MAX) + 1, u64::MAX] {
            assert_eq!(
                links(&stat(serial, InodeKind::Directory, refs)),
                Ok((FileType::Directory, 1)),
                "directory {serial} with {refs} namespace references"
            );
        }
    }
}

#[test]
fn directory_link_count_cases_fuse_removed_directory_reports_zero() {
    for serial in [1, 2, 9, ROOT + 1, u64::MAX - 1] {
        assert_eq!(
            links(&stat(serial, InodeKind::Directory, 0)),
            Ok((FileType::Directory, 0)),
            "removed directory {serial}"
        );
    }
}

#[test]
fn directory_link_count_cases_fuse_files_keep_exact_hard_link_count() {
    for refs in [0_u64, 1, 2, 3, 65_000, u64::from(u32::MAX)] {
        assert_eq!(
            links(&stat(9, InodeKind::RegularFile, refs)),
            Ok((FileType::RegularFile, refs as u32)),
            "file with {refs} names"
        );
        assert_eq!(
            links(&stat(9, InodeKind::Symlink, refs)),
            Ok((FileType::Symlink, refs as u32)),
            "symlink with {refs} names"
        );
    }
    // A file's count is exact or refused, never clamped.
    let over = u64::from(u32::MAX) + 1;
    assert_eq!(
        links(&stat(9, InodeKind::RegularFile, over)),
        Err(Errno::EOVERFLOW)
    );
}
