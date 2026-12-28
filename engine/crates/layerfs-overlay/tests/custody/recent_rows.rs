//! The kept copies of the last rows answer what their statements would,
//! through every kind of job that writes a row of the view. Public API only:
//! a failed job empties the copies, so the same question asked before and
//! after one is answered with and without them.
use crate::support::fixture::{forget_rows, Temp};
use layerfs_overlay::*;
use std::sync::Arc;

const DIRECTORIES: [u64; 3] = [2, 3, 4];
/// The files' serials are so far apart that all their rows share two sets of
/// four places, and there are more names than places for them.
const FILES: u64 = 24;
const APART: u64 = 16;
const NAMES: u64 = 12;

struct Random(u64);
impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % limit
    }
}
fn node(serial: u64, kind: InodeKind, size: u64, stamp: i64) -> Inode {
    let directory = kind == InodeKind::Directory;
    Inode {
        serial,
        kind,
        mode: if directory { 0o755 } else { 0o644 },
        mtime_seconds: stamp,
        mtime_nanoseconds: 7,
        nlink: 1,
        size,
        inherited_cutoff: 0,
        born: 0,
        entries: if directory { stamp as u64 } else { 0 },
        subdirs: 0,
    }
}
/// A name of the test; every fourth is as long as a name can be.
fn name(at: u64) -> Vec<u8> {
    match at % 4 {
        0 => format!("{at:0255}").into_bytes(),
        _ => format!("n{at}").into_bytes(),
    }
}
fn bound(parent: u64, at: u64, serial: u64) -> DirectoryEntryChange {
    DirectoryEntryChange {
        parent,
        name: name(at),
        binding: Binding::Bound {
            serial,
            inherited: false,
        },
    }
}
fn removed(parent: u64, at: u64, inherited: bool) -> DirectoryEntryChange {
    DirectoryEntryChange {
        parent,
        name: name(at),
        binding: Binding::Removed { inherited },
    }
}
fn apply(db: &Overlay, changes: &Changes) -> OverlayResult<()> {
    let source = db.acquire_base_source(1)?;
    let result = db.apply(source, changes);
    db.release_base_source(source)?;
    db.reply_attempted(result?)
}
type Answers = (Vec<Option<Inode>>, Vec<NameLayers>);
fn answers(
    db: &Overlay,
    serials: impl IntoIterator<Item = u64>,
    names: impl IntoIterator<Item = (u64, u64)>,
) -> Answers {
    let source = db.acquire_base_source(1).unwrap();
    let rows = db.source_rows(source).unwrap();
    let inodes = serials
        .into_iter()
        .map(|serial| rows.inode(serial).unwrap())
        .collect();
    let names = names
        .into_iter()
        .map(|(parent, at)| rows.name(parent, &name(at)).unwrap())
        .collect();
    db.release_base_source(source).unwrap();
    (inodes, names)
}
#[test]
fn the_kept_rows_answer_what_the_file_holds() {
    for seed in 1..=6 {
        run(seed);
    }
}
fn run(seed: u64) {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([21; 32]).unwrap();
    let mut random = Random(seed);
    let mut capture = None;
    let mut cursor = MaintenanceCursor::default();
    // A removed file's serial is never used again.
    let mut files: Vec<u64> = (0..FILES).map(|at| 100 + at * APART).collect();
    let mut open: Vec<OpenFile> = Vec::new();
    let mut last = 100 + FILES * APART;
    for stamp in 1..=900_i64 {
        let parent = DIRECTORIES[random.below(3) as usize];
        let (place, at) = (random.below(FILES) as usize, random.below(NAMES));
        let file = files[place];
        let size = random.below(3) * 5_000;
        let directory = node(parent, InodeKind::Directory, 0, stamp);
        let mut changed = node(file, InodeKind::File, size, stamp);
        let mut changes = Changes::default();
        match random.below(15) {
            0..=2 => {
                changes.inodes = vec![directory, changed];
                changes.directory_entries = vec![bound(parent, at, file)];
            }
            3 => changes.inodes = vec![changed],
            4 | 5 => {
                changes.inodes = vec![node(file, InodeKind::File, 9_000, stamp)];
                changes.write = Some(PayloadWrite {
                    serial: file,
                    offset: random.below(2) * 4_000,
                    data: Arc::from(&[stamp as u8; 5_000][..]),
                });
            }
            6 => {
                changes.inodes = vec![directory];
                changes.directory_entries = vec![
                    removed(parent, at, false),
                    bound(parent, (at + 1) % NAMES, file),
                ];
            }
            7 => {
                changes.inodes = vec![directory];
                changes.directory_entries = vec![removed(parent, at, random.below(2) == 0)];
            }
            8 => {
                // Fails at its second row when the serial has one already,
                // after the first was written.
                changes.created = Some(file);
                changes.inodes = vec![directory, changed];
                changes.directory_entries = vec![bound(parent, at, file)];
            }
            9 => {
                changed.nlink = 0;
                changes.detached = Some(file);
                changes.inodes = vec![directory, changed];
                changes.directory_entries = vec![removed(parent, at, false)];
                files[place] = last;
                last += APART;
            }
            10 if open.len() < 3 => {
                open.push(crate::support::fixture::kernel_open_file(
                    &db,
                    stamp as u64,
                    &changed,
                    true,
                ));
            }
            10 | 11 => {
                if !open.is_empty() {
                    crate::support::fixture::kernel_close_open_file(&db, open.remove(0)).unwrap();
                }
            }
            12 => match capture.take() {
                None => capture = db.capture().ok(),
                Some(held) if random.below(2) == 0 => {
                    db.install(held, [stamp as u8; 32]).unwrap();
                }
                Some(held) => db.resolve_failed_capture(held).unwrap(),
            },
            _ => {
                if let Some(step) = db.maintain(cursor).unwrap() {
                    cursor = step.cursor;
                }
            }
        }
        if !changes.inodes.is_empty() {
            let result = apply(&db, &changes);
            assert!(result.is_ok() || changes.created.is_some(), "{result:?}");
        }
        // The rows of the last job first: they are the ones that are kept.
        let near = || {
            answers(
                &db,
                [parent, file],
                [(parent, at), (parent, (at + 1) % NAMES)],
            )
        };
        let all = || {
            let names = DIRECTORIES
                .into_iter()
                .flat_map(|parent| (0..NAMES).map(move |at| (parent, at)));
            answers(&db, DIRECTORIES.into_iter().chain(files.clone()), names)
        };
        let kept = (near(), all());
        forget_rows(&db);
        assert_eq!((near(), all()), kept, "seed {seed} step {stamp}");
    }
}
/// A second job on the rows of the first runs no reading statement, whatever
/// the length of the name.
#[test]
fn the_next_job_does_not_read_the_rows_of_the_last_one_again() {
    assert_eq!([name(1).len(), name(4).len()], [2, 255]);
    next_job(1);
    next_job(4);
}
fn next_job(at: u64) {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([22; 32]).unwrap();
    let created = Changes {
        created: Some(100),
        inodes: vec![
            node(2, InodeKind::Directory, 0, 1),
            node(100, InodeKind::File, 0, 1),
        ],
        directory_entries: vec![bound(2, at, 100)],
        ..Changes::default()
    };
    apply(&db, &created).unwrap();
    let before = db.diagnostics();
    let source = db.acquire_base_source(1).unwrap();
    let rows = db.source_rows(source).unwrap();
    assert_eq!(rows.inode(100).unwrap().map(|inode| inode.size), Some(0));
    assert_eq!(rows.name(2, &name(at)).unwrap().active, Some(Some(100)));
    // A name nobody changed, in a directory with a changed one.
    assert_eq!(rows.name(2, b"other").unwrap().active, None);
    db.release_base_source(source).unwrap();
    apply(
        &db,
        &Changes {
            inodes: vec![node(100, InodeKind::File, 0, 2)],
            ..Changes::default()
        },
    )
    .unwrap();
    let ran = db.diagnostics().since(&before);
    let ran: u64 = ran.statements.iter().map(|family| family.executions).sum();
    assert_eq!(ran, 1, "only the row write, which is its own transaction");
}
/// Eight clients that take turns in one Workspace, each in a directory and on
/// files of its own, find what their last jobs read and wrote.
#[test]
fn clients_that_take_turns_do_not_read_their_rows_again() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([23; 32]).unwrap();
    let file = |client: u64, at: u64| 100 + client * 4 + at;
    for at in 0..4 {
        for client in 0..8 {
            let created = Changes {
                created: Some(file(client, at)),
                inodes: vec![
                    node(2 + client, InodeKind::Directory, 0, 1 + at as i64),
                    node(file(client, at), InodeKind::File, 0, 1),
                ],
                directory_entries: vec![bound(2 + client, at, file(client, at))],
                ..Changes::default()
            };
            apply(&db, &created).unwrap();
        }
    }
    let before = db.diagnostics();
    for client in 0..8 {
        let serials = (0..4).map(|at| file(client, at)).chain([2 + client]);
        let (inodes, names) = answers(&db, serials, [(2 + client, 3)]);
        assert!(inodes.iter().all(Option::is_some));
        assert_eq!(names[0].active, Some(Some(file(client, 3))));
    }
    let ran = db.diagnostics().since(&before);
    let ran: u64 = ran.statements.iter().map(|family| family.executions).sum();
    assert_eq!(ran, 0, "every row and the last name of each is still kept");
}
