//! Checks the rows without a hook: they and their limit are private, and it
//! is far too large to reach with real files.
use layerfs_content::inode_leaf::InodeKind;
use std::path::Path;

/// What the rows name of their crate.
pub mod error {
    pub use layerfs_project::{ProjectError, SourceRefusal};
}
#[allow(dead_code)]
#[path = "../../src/import/rows.rs"]
mod rows;
#[allow(dead_code)]
#[path = "../../src/import/stamp.rs"]
mod stamp;

fn stamp(ino: u64, len: u64) -> stamp::Stamp {
    stamp::Stamp {
        dev: 1,
        ino,
        len,
        mode: 0o100_644,
        mtime: 0,
        mtime_nsec: 0,
        ctime: 0,
        ctime_nsec: 0,
    }
}

/// Rows within a small limit hold no byte more, the sorts included, and are
/// refused with the entries they hold.
#[test]
fn rows_past_the_limit_are_refused_with_the_entries_read() {
    for limit in [1 << 20, 4 << 20, 6 << 20, 10 << 20] {
        let mut rows = rows::Rows::within(Path::new("/source"), limit);
        let mut read = 0;
        let mut fill = || {
            rows.root(&stamp(0, 0))?;
            for ino in 1u64.. {
                read = ino;
                rows.child(&ino.to_be_bytes(), InodeKind::RegularFile, &stamp(ino, 0))?;
                if ino % 20_000 == 0 {
                    rows.place(0)?;
                }
            }
            Ok(())
        };
        let refused: Result<(), error::ProjectError> = fill();
        let Err(error::ProjectError::TooManyEntries { entries }) = refused else {
            panic!("{limit}: {refused:?}");
        };
        // The root and the files before, or with this one while it is placed.
        assert!((read..=read + 1).contains(&entries), "{limit}: {entries}");
        assert!(rows.most_bytes() <= limit, "{limit}: {}", rows.most_bytes());
    }
}

/// So is the sort that finds the hard links: rows that fit alone are refused
/// where it no longer does, and joined with room for it.
#[test]
fn the_sort_of_the_files_is_within_the_limit() {
    const FILES: usize = 60_000;
    let filled = |limit| {
        let mut rows = rows::Rows::within(Path::new("/source"), limit);
        rows.root(&stamp(0, 0)).unwrap();
        for ino in 1..=FILES as u64 {
            (rows.child(&ino.to_be_bytes(), InodeKind::RegularFile, &stamp(ino, 0))).unwrap();
            if ino % 1_000 == 0 {
                rows.place(0).unwrap();
            }
        }
        rows
    };
    let alone = filled(usize::MAX).most_bytes();
    let refused = filled(alone).join().unwrap_err();
    let error::ProjectError::TooManyEntries { entries } = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(entries, FILES as u64 + 1);
    let sort = FILES * size_of::<u32>();
    let mut rows = filled(alone + sort);
    rows.join().unwrap();
    assert!(rows.most_bytes() <= alone + sort);
}

/// The names of the folder being read are counted while they wait for their
/// numbers, and twice while they move to a wider buffer.
#[test]
fn the_names_of_an_unread_folder_are_counted() {
    let mut rows = rows::Rows::new(Path::new("/source"));
    rows.root(&stamp(0, 0)).unwrap();
    let before = rows.most_bytes();
    // Links: the block of names the root began is all they need besides.
    for ino in 1..=40_000u64 {
        let name = ino.to_be_bytes();
        (rows.child(&name, InodeKind::Symlink, &stamp(ino, 0))).unwrap();
    }
    assert_eq!(rows.most_bytes() - before, (32_768 + 65_536) * 24);
}

/// Of several hard links that changed, the first in the order of the entries
/// is named, whatever order the inodes have.
#[test]
fn the_first_of_several_changed_hard_links_is_named() {
    let mut rows = rows::Rows::new(Path::new("/source"));
    rows.root(&stamp(0, 0)).unwrap();
    let names = [("a", 2), ("b", 1), ("c", 2), ("d", 1), ("e", 3), ("f", 3)];
    for (at, (name, ino)) in names.into_iter().enumerate() {
        // The later name of each file was scanned with another length.
        let later = names[..at].iter().any(|(_, seen)| *seen == ino);
        let stamp = stamp(ino, u64::from(later));
        (rows.child(name.as_bytes(), InodeKind::RegularFile, &stamp)).unwrap();
    }
    rows.place(0).unwrap();
    let error = rows.join().unwrap_err();
    let error::ProjectError::InvalidInput { reason, path } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(*reason, error::SourceRefusal::Changed);
    assert_eq!(*path, Path::new("/source/c"));
}
