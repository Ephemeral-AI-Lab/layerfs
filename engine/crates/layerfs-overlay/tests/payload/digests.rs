//! #364 item 2 (b): a captured file's whole-content digest exists only when
//! every byte it holds was appended by the Workspace, no later change touched
//! its row and it is empty or long enough for a Store to look it up. Public engine API only: compound jobs, opens and capture.
use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::{kernel_close_open_file, kernel_open_file, Temp};
use std::sync::Arc;

const DIRECTORY: u64 = 50;
const FILE: u64 = 60;
const LONG: u64 = DIGEST_FLOOR;

/// The shortest content a digest is kept for, and `tail` after it.
fn long(tail: &[u8]) -> Vec<u8> {
    let mut bytes: Vec<u8> = (0..LONG).map(|at| (at % 251) as u8).collect();
    bytes.extend_from_slice(tail);
    bytes
}
fn digest(bytes: &[u8]) -> Option<[u8; 32]> {
    Some(*blake3::hash(bytes).as_bytes())
}

fn node(serial: u64, kind: InodeKind, size: u64) -> Inode {
    Inode {
        serial,
        kind,
        mode: if kind == InodeKind::Directory {
            0o755
        } else {
            0o644
        },
        mtime_seconds: 11,
        mtime_nanoseconds: 13,
        nlink: 1,
        size,
        inherited_cutoff: 0,
        born: 0,
        entries: u64::from(kind == InodeKind::Directory),
    }
}
fn apply(db: &Overlay, changes: &Changes) {
    let base = db.acquire_base_source(1).unwrap();
    let publication = db.apply(base, changes).unwrap();
    db.reply_attempted(publication).unwrap();
    db.release_base_source(base).unwrap();
}
/// A fresh empty file bound in a fresh directory.
fn created() -> (Temp, Overlay) {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([211; 32]).unwrap();
    apply(
        &db,
        &Changes {
            created: Some(FILE),
            inodes: vec![
                node(DIRECTORY, InodeKind::Directory, 0),
                node(FILE, InodeKind::File, 0),
            ],
            directory_entries: vec![DirectoryEntryChange {
                parent: DIRECTORY,
                name: b"f".to_vec(),
                binding: Binding::Bound {
                    serial: FILE,
                    inherited: false,
                },
            }],
            ..Changes::default()
        },
    );
    (temp, db)
}
fn write(db: &Overlay, open: Option<OpenFile>, offset: u64, data: &[u8], size: u64) {
    apply(
        db,
        &Changes {
            open,
            inodes: vec![node(FILE, InodeKind::File, size)],
            write: Some(PayloadWrite {
                serial: FILE,
                offset,
                data: Arc::from(data),
            }),
            ..Changes::default()
        },
    );
}
fn captured(db: &Overlay) -> Option<[u8; 32]> {
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let digest = db.captured_digests(reader, &[FILE]).unwrap()[0].map(|row| row.digest);
    db.release_captured_reader(reader).unwrap();
    digest
}

#[test]
fn appended_bytes_carry_their_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    write(&db, None, LONG, b"world", LONG + 5);
    assert_eq!(captured(&db), digest(&long(b"world")));
}

#[test]
fn an_empty_created_file_carries_the_empty_digest() {
    let (_temp, db) = created();
    assert_eq!(captured(&db), digest(b""));
}

#[test]
fn a_write_at_another_offset_has_no_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    write(&db, None, 0, b"j", LONG);
    assert_eq!(captured(&db), None);
}

#[test]
fn a_cell_change_has_no_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    let mut data = Box::new([0_u8; CELL_BYTES]);
    data[..3].copy_from_slice(b"abc");
    let mut validity = Box::new([0_u8; MASK_BYTES]);
    validity[0] = 0b111;
    apply(
        &db,
        &Changes {
            inodes: vec![node(FILE, InodeKind::File, LONG)],
            cell: Some((
                FILE,
                Cell {
                    offset: 0,
                    data,
                    validity,
                },
            )),
            ..Changes::default()
        },
    );
    assert_eq!(captured(&db), None);
}

#[test]
fn truncate_then_write_has_no_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    apply(
        &db,
        &Changes {
            inodes: vec![node(FILE, InodeKind::File, 0)],
            ..Changes::default()
        },
    );
    write(&db, None, 0, &long(b""), LONG);
    assert_eq!(captured(&db), None);
}

#[test]
fn a_hard_link_has_no_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    let mut linked = node(FILE, InodeKind::File, LONG);
    linked.nlink = 2;
    apply(
        &db,
        &Changes {
            inodes: vec![linked],
            directory_entries: vec![DirectoryEntryChange {
                parent: DIRECTORY,
                name: b"g".to_vec(),
                binding: Binding::Bound {
                    serial: FILE,
                    inherited: false,
                },
            }],
            ..Changes::default()
        },
    );
    assert_eq!(captured(&db), None);
}

/// A mode or time change touches no byte: the digest still describes the
/// row. Whether the mode equals a base file's is the Commit's own check.
#[test]
fn a_later_mode_change_keeps_the_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    let mut changed = node(FILE, InodeKind::File, LONG);
    changed.mode = 0o600;
    changed.mtime_seconds = 99;
    apply(
        &db,
        &Changes {
            inodes: vec![changed],
            ..Changes::default()
        },
    );
    assert_eq!(captured(&db), digest(&long(b"")));
}

#[test]
fn appends_after_a_mode_change_continue_the_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    let mut changed = node(FILE, InodeKind::File, LONG);
    changed.mode = 0o600;
    apply(
        &db,
        &Changes {
            inodes: vec![changed],
            ..Changes::default()
        },
    );
    write(&db, None, LONG, b"lo", LONG + 2);
    assert_eq!(captured(&db), digest(&long(b"lo")));
}

#[test]
fn a_size_change_without_bytes_has_no_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    apply(
        &db,
        &Changes {
            inodes: vec![node(FILE, InodeKind::File, LONG + 4)],
            ..Changes::default()
        },
    );
    assert_eq!(captured(&db), None);
}

fn opened(db: &Overlay) -> OpenFile {
    kernel_open_file(db, 7, &node(FILE, InodeKind::File, 0), true)
}

/// Nothing says that a file is complete, so an open one has the digest of
/// what the capture sealed, and the next capture that of what came after.
#[test]
fn a_file_that_grows_over_a_capture_has_the_digest_of_the_sealed_bytes() {
    let (_temp, db) = created();
    let open = opened(&db);
    write(&db, Some(open), 0, &long(b""), LONG);
    let capture = db.capture().unwrap();
    write(&db, Some(open), LONG, b"more", LONG + 4);
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let sealed = db.captured_digests(reader, &[FILE]).unwrap()[0].unwrap();
    assert_eq!(
        (Some(sealed.digest), sealed.length),
        (digest(&long(b"")), LONG)
    );
    db.release_captured_reader(reader).unwrap();
    db.resolve_failed_capture(capture).unwrap();
    let mut cursor = MaintenanceCursor::default();
    while let Some(step) = db.maintain(cursor).unwrap() {
        cursor = step.cursor;
    }
    assert_eq!(captured(&db), digest(&long(b"more")));
    kernel_close_open_file(&db, open).unwrap();
}

/// A change that is no append between the capture and the Commit's question
/// ends the following: the Commit goes without the digest.
#[test]
fn a_file_overwritten_after_its_capture_has_no_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    let capture = db.capture().unwrap();
    write(&db, None, 0, b"j", LONG);
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    assert_eq!(db.captured_digests(reader, &[FILE]).unwrap(), [None]);
    db.release_captured_reader(reader).unwrap();
}

/// One more file than are followed at once: the digest of the one that was
/// not appended to for longest is stored, and a mode change moves it along.
#[test]
fn a_file_beyond_the_followed_ones_keeps_its_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    let others = FILE + 1..=FILE + FOLLOWED_FILES as u64;
    for serial in others.clone() {
        let written = Changes {
            created: Some(serial),
            inodes: vec![node(serial, InodeKind::File, LONG)],
            write: Some(PayloadWrite {
                serial,
                offset: 0,
                data: Arc::from(long(b"")),
            }),
            ..Changes::default()
        };
        let empty = Changes {
            created: Some(serial),
            inodes: vec![node(serial, InodeKind::File, 0)],
            ..Changes::default()
        };
        apply(&db, &empty);
        apply(
            &db,
            &Changes {
                created: None,
                ..written
            },
        );
    }
    let stored = || db.resources().unwrap().counts.digest_rows;
    assert_eq!(stored(), 1);
    let mut changed = node(FILE, InodeKind::File, LONG);
    changed.mode = 0o600;
    apply(
        &db,
        &Changes {
            inodes: vec![changed],
            ..Changes::default()
        },
    );
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    for serial in std::iter::once(FILE).chain(others) {
        let found = db.captured_digests(reader, &[serial]).unwrap()[0];
        assert_eq!(found.map(|row| row.digest), digest(&long(b"")), "{serial}");
    }
    db.release_captured_reader(reader).unwrap();
}

#[test]
fn a_descriptor_write_closed_before_capture_carries_its_digest() {
    let (_temp, db) = created();
    let open = opened(&db);
    write(&db, Some(open), 0, b"hel", 3);
    write(&db, Some(open), 3, &long(b"lo")[3..], LONG + 2);
    kernel_close_open_file(&db, open).unwrap();
    let mut whole = long(b"lo");
    whole[..3].copy_from_slice(b"hel");
    assert_eq!(captured(&db), digest(&whole));
}

#[test]
fn a_finished_file_opened_again_during_the_commit_keeps_its_digest() {
    let (_temp, db) = created();
    write(&db, None, 0, &long(b""), LONG);
    let open = opened(&db);
    assert_eq!(captured(&db), digest(&long(b"")));
    kernel_close_open_file(&db, open).unwrap();
}

/// The fold of a failed Commit writes the file's row again with the sequence
/// that the next change takes as well. A file closed in between has no digest:
/// it would be found for the bytes of that change.
#[test]
fn a_file_closed_after_a_failed_commit_and_overwritten_has_no_digest() {
    let (_temp, db) = created();
    let open = opened(&db);
    write(&db, Some(open), 0, &long(b""), LONG);
    let failed = db.capture().unwrap();
    db.resolve_failed_capture(failed).unwrap();
    let mut cursor = MaintenanceCursor::default();
    while let Some(step) = db.maintain(cursor).unwrap() {
        cursor = step.cursor;
    }
    kernel_close_open_file(&db, open).unwrap();
    let open = opened(&db);
    write(&db, Some(open), 0, b"j", LONG);
    kernel_close_open_file(&db, open).unwrap();
    assert_eq!(captured(&db), None);
}

/// No Store looks up the digest of a small file: its last close runs no
/// statement and its capture offers none.
#[test]
fn a_small_file_is_closed_without_a_statement_and_has_no_digest() {
    let (_temp, db) = created();
    let open = opened(&db);
    write(&db, Some(open), 0, &long(b"")[1..], LONG - 1);
    let before = db.diagnostics();
    kernel_close_open_file(&db, open).unwrap();
    let ran = db.diagnostics().since(&before);
    let ran: u64 = ran.statements.iter().map(|family| family.executions).sum();
    assert_eq!(ran, 0);
    assert_eq!(captured(&db), None);
}

/// The inode row says that the file never held a byte: its last close runs
/// no statement, and its first write is followed whatever came in between.
#[test]
fn an_empty_file_is_closed_without_a_statement_and_followed_from_its_first_write() {
    let (_temp, db) = created();
    let open = opened(&db);
    let before = db.diagnostics();
    kernel_close_open_file(&db, open).unwrap();
    let ran = db.diagnostics().since(&before);
    let ran: u64 = ran.statements.iter().map(|family| family.executions).sum();
    assert_eq!(ran, 0);
    let mut changed = node(FILE, InodeKind::File, 0);
    changed.mode = 0o600;
    apply(
        &db,
        &Changes {
            inodes: vec![changed],
            ..Changes::default()
        },
    );
    let open = opened(&db);
    write(&db, Some(open), 0, &long(b"")[..3], 3);
    write(&db, Some(open), 3, &long(b"")[3..], LONG);
    kernel_close_open_file(&db, open).unwrap();
    assert_eq!(captured(&db), digest(&long(b"")));
}

/// A small truncate leaves no row behind, but the file has held bytes: it is
/// not followed again.
#[test]
fn a_small_file_truncated_to_nothing_has_no_digest_afterwards() {
    let (_temp, db) = created();
    write(&db, None, 0, b"hello", 5);
    apply(
        &db,
        &Changes {
            inodes: vec![node(FILE, InodeKind::File, 0)],
            ..Changes::default()
        },
    );
    write(&db, None, 0, &long(b""), LONG);
    assert_eq!(captured(&db), None);
}

#[test]
fn small_chunks_are_followed_to_a_digest_of_the_whole() {
    let (_temp, db) = created();
    let half = LONG / 2;
    let whole = long(b"");
    write(&db, None, 0, &whole[..half as usize], half);
    write(&db, None, half, &whole[half as usize..], LONG);
    assert_eq!(captured(&db), digest(&whole));
}

/// Appends of 1,000 bytes from `from` up to `to` bytes of `whole`.
fn grow(db: &Overlay, open: OpenFile, whole: &[u8], from: usize, to: usize) {
    for at in (from..to).step_by(1_000) {
        let end = to.min(at + 1_000);
        write(db, Some(open), at as u64, &whole[at..end], end as u64);
    }
}

/// A short file is not hashed while it grows: the write that makes it long
/// enough takes the earlier bytes from its rows.
#[test]
fn small_appends_are_hashed_once_a_digest_can_be_kept() {
    let whole = long(&[7; 9_500]);
    for sealed in [None, Some(50_000), Some(LONG as usize + 2_000)] {
        let (_temp, db) = created();
        let open = opened(&db);
        let half = sealed.unwrap_or(1_000);
        grow(&db, open, &whole, 0, half);
        if sealed.is_some() {
            // A capture that failed: the bytes lie in two generations.
            let capture = db.capture().unwrap();
            write(
                &db,
                Some(open),
                half as u64,
                &whole[half..half + 9],
                half as u64 + 9,
            );
            db.resolve_failed_capture(capture).unwrap();
        } else {
            write(
                &db,
                Some(open),
                half as u64,
                &whole[half..half + 9],
                half as u64 + 9,
            );
        }
        grow(&db, open, &whole, half + 9, whole.len());
        kernel_close_open_file(&db, open).unwrap();
        let mut cursor = MaintenanceCursor::default();
        while let Some(step) = db.maintain(cursor).unwrap() {
            cursor = step.cursor;
        }
        assert_eq!(captured(&db), digest(&whole), "sealed at {sealed:?}");
    }
}

/// Bytes an install made the file's base are no rows any more: the file is
/// followed no further, whatever the overlay still holds of it.
#[test]
fn a_file_that_grows_long_over_an_installed_part_has_no_digest() {
    let (_temp, db) = created();
    let whole = long(b"");
    let open = opened(&db);
    grow(&db, open, &whole, 0, 60_000);
    let capture = db.capture().unwrap();
    db.install(capture, [212; 32]).unwrap();
    for at in (60_000..whole.len()).step_by(1_000) {
        let end = whole.len().min(at + 1_000);
        let mut inode = node(FILE, InodeKind::File, end as u64);
        // The caller names the length it reads in the base.
        inode.inherited_cutoff = 60_000;
        apply(
            &db,
            &Changes {
                open: Some(open),
                inodes: vec![inode],
                write: Some(PayloadWrite {
                    serial: FILE,
                    offset: at as u64,
                    data: Arc::from(&whole[at..end]),
                }),
                ..Changes::default()
            },
        );
    }
    kernel_close_open_file(&db, open).unwrap();
    assert_eq!(captured(&db), None);
}

/// A job that failed published none of its bytes: a file extended to the
/// same length afterwards does not have the digest of those bytes.
#[test]
fn a_failed_append_ends_the_following() {
    let (_temp, db) = created();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let open = opened(&db);
    write(&db, Some(open), 0, &long(b""), LONG);
    let failed = db.mutate_kernel_visit(mount, 1, 1, None, |_, _| {
        let changes = Changes {
            inodes: vec![node(FILE, InodeKind::File, LONG + 3)],
            write: Some(PayloadWrite {
                serial: FILE,
                offset: LONG,
                data: Arc::from(&b"abc"[..]),
            }),
            ..Changes::default()
        };
        // Refused after the changes are applied: the file is no directory.
        let effect = KernelEffect::Entry {
            serial: FILE,
            parent: DIRECTORY,
            directory: true,
        };
        Ok(Some((changes, effect)))
    });
    assert!(failed.is_err());
    apply(
        &db,
        &Changes {
            inodes: vec![node(FILE, InodeKind::File, LONG + 3)],
            ..Changes::default()
        },
    );
    kernel_close_open_file(&db, open).unwrap();
    assert_eq!(captured(&db), None);
}
