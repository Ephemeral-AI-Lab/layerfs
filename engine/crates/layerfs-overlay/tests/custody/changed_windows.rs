//! The changes the installed base does not hold yet, read in windows of any
//! size while one generation or two hold them, against a model: of a name or
//! an inode with two rows the upper one, once.
use crate::support::fixture::{kernel_open_file, Temp};
use layerfs_overlay::*;
use std::collections::{BTreeMap, BTreeSet};

/// The one fact a consistent caller supplies for a name in a generation: here
/// whether the immutable base binds it.
fn in_base(parent: u64, name: &[u8]) -> bool {
    (name.iter().map(|byte| u64::from(*byte)).sum::<u64>() + parent) % 3 == 0
}

/// The inode a name binds: for the shortest names one of the directories that
/// hold the names.
fn target(parent: u64, name: &[u8]) -> u64 {
    match name {
        [byte] => 2 + (parent + u64::from(*byte)) % 5,
        _ => parent * 1000 + name.len() as u64,
    }
}

fn kind_of(serial: u64) -> InodeKind {
    match serial % 5 {
        0 => InodeKind::Directory,
        1 => InodeKind::Symlink,
        _ => InodeKind::File,
    }
}

type Names = BTreeMap<(u64, Vec<u8>), Option<u64>>;

/// The rows of the sealed generation below those of the active one.
#[derive(Default)]
struct Model {
    names: [Names; 2],
    /// The mode each changed inode has.
    inodes: [BTreeMap<u64, u16>; 2],
}

impl Model {
    fn name(&mut self, db: &Overlay, source: BaseSource, at: usize, key: (u64, Vec<u8>)) {
        let (parent, name) = key.clone();
        let inherited = match self.names[0].get(&key).filter(|_| at == 1) {
            Some(below) => below.is_some(),
            None => in_base(parent, &name),
        };
        let serial = match self.names[at].get(&key).copied().flatten() {
            Some(_) => None,
            None => Some(target(parent, &name)),
        };
        let binding = match serial {
            Some(serial) => Binding::Bound { serial, inherited },
            None => Binding::Removed { inherited },
        };
        let changes = Changes {
            directory_entries: vec![DirectoryEntryChange {
                parent,
                name,
                binding,
            }],
            ..Changes::default()
        };
        let publication = db.apply(source, &changes).unwrap();
        db.reply_attempted(publication).unwrap();
        if serial.is_some() || inherited {
            self.names[at].insert(key, serial);
        } else {
            self.names[at].remove(&key);
        }
    }
    fn inode(&mut self, db: &Overlay, source: BaseSource, at: usize, serial: u64, mode: u16) {
        let kind = kind_of(serial);
        let mode = if kind == InodeKind::Symlink {
            0o777
        } else {
            mode
        };
        let changes = Changes {
            inodes: vec![Inode {
                serial,
                kind,
                mode,
                mtime_seconds: 1,
                mtime_nanoseconds: 2,
                nlink: 1,
                size: 0,
                inherited_cutoff: 0,
                born: 0,
                entries: 0,
            }],
            ..Changes::default()
        };
        let publication = db.apply(source, &changes).unwrap();
        db.reply_attempted(publication).unwrap();
        self.inodes[at].insert(serial, mode);
    }
    /// What the Workspace shows of its changed names: a name the base lacks
    /// that was made in one generation and removed in the next is left out.
    fn shown(&self) -> Vec<ChangedName> {
        let mut names = self.names[0].clone();
        names.extend(self.names[1].clone());
        names
            .into_iter()
            .map(|((parent, name), serial)| {
                let inherited = in_base(parent, &name);
                let row = |serial: &u64| self.inodes.iter().any(|rows| rows.contains_key(serial));
                let kind = serial.filter(row).map(kind_of);
                let entry = DirectoryEntry {
                    inherited,
                    parent,
                    name,
                    serial,
                };
                (entry, kind)
            })
            .filter(|(entry, _)| entry.serial.is_some() || entry.inherited)
            .collect()
    }
    fn shown_inodes(&self) -> Vec<(u64, u16)> {
        let mut inodes = self.inodes[0].clone();
        inodes.extend(self.inodes[1].clone());
        inodes.into_iter().collect()
    }
    /// Every window of `rows` rows together is the whole, in order.
    fn check(&self, db: &Overlay, rows: usize) {
        let (mut names, mut after) = (Vec::new(), None::<(u64, Vec<u8>)>);
        loop {
            let from = after
                .as_ref()
                .map(|(parent, name)| (*parent, name.as_slice()));
            let window = db.changed_names(from, rows).unwrap();
            assert!(window.len() <= rows.min(CHANGED_ROWS));
            let Some((last, _)) = window.last() else {
                break;
            };
            after = Some((last.parent, last.name.clone()));
            names.extend(window);
        }
        names.retain(|(entry, _)| entry.serial.is_some() || entry.inherited);
        assert_eq!(names, self.shown(), "in windows of {rows}");
        let (mut inodes, mut cursor) = (Vec::new(), 0);
        loop {
            let window = db.changed_inodes(cursor, rows).unwrap();
            assert!(window.len() <= rows.min(CHANGED_ROWS));
            let Some(last) = window.last() else { break };
            cursor = last.serial;
            inodes.extend(window.iter().map(|inode| (inode.serial, inode.mode)));
        }
        assert_eq!(inodes, self.shown_inodes(), "in windows of {rows}");
        self.check_folders(db);
    }
    /// The counts say no less than what the Workspace shows, and no more than
    /// the rows of both generations: what changed in both can count twice.
    /// With one generation they are what it shows.
    fn check_counts(&self, db: &Overlay) {
        let state = db.state().unwrap();
        let shown = (self.shown_inodes().len(), self.shown().len());
        let rows = (
            self.inodes[0].len() + self.inodes[1].len(),
            self.names[0].len() + self.names[1].len(),
        );
        let (inodes, names) = state.uncommitted();
        let counted = (inodes as usize, names as usize);
        assert!(shown.0 <= counted.0 && counted.0 <= rows.0, "{state:?}");
        assert!(shown.1 <= counted.1 && counted.1 <= rows.1, "{state:?}");
        if state.captured.is_none() && state.consolidating.is_none() {
            assert_eq!(counted, shown, "{state:?}");
            assert_eq!(
                (state.sealed_inodes, state.sealed_directory_entries),
                (0, 0)
            );
        }
    }
    /// The names that bind a directory with changed names below it, and those
    /// that bind some inodes asked for, in the order of the names.
    fn check_folders(&self, db: &Overlay) {
        let shown = self.shown();
        let parents: BTreeSet<u64> = shown.iter().map(|(entry, _)| entry.parent).collect();
        let wanted: BTreeSet<u64> = (shown.iter().filter_map(|(entry, _)| entry.serial))
            .step_by(17)
            .collect();
        let pass = |down| {
            let (mut names, mut next, mut windows) = (BTreeSet::new(), None::<NameRow>, 0);
            loop {
                let window = db.changed_folders(next.as_ref(), down, &wanted).unwrap();
                assert!(window.names.len() <= FOLDER_ROWS);
                names.extend(
                    (window.names)
                        .into_iter()
                        .map(|link| (link.serial, link.parent, link.name)),
                );
                windows += 1;
                let last = std::mem::replace(&mut next, window.next);
                match (&last, &next) {
                    (_, None) => break,
                    (Some(last), Some(next)) => assert_eq!(last < next, !down),
                    (None, Some(_)) => {}
                }
            }
            assert!(windows <= 2 + 2 * shown.len() / FOLDER_ROWS);
            names
        };
        let marked = pass(false);
        assert_eq!(pass(true), marked);
        let expected: Vec<_> = (shown.iter())
            .filter_map(|(entry, _)| Some((entry.serial?, entry)))
            .filter(|(serial, _)| wanted.contains(serial) || parents.contains(serial))
            .collect();
        // A folder that lost its last change keeps its mark.
        for (serial, entry) in &expected {
            assert!(marked.contains(&(*serial, entry.parent, entry.name.clone())));
        }
        let shown: BTreeSet<_> = (shown.iter())
            .filter_map(|(entry, _)| Some((entry.serial?, entry.parent, entry.name.clone())))
            .collect();
        assert!(marked.is_subset(&shown));
    }
}

#[test]
fn a_window_shows_the_upper_row_while_a_capture_runs_and_as_it_folds_back() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([2; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let mut model = Model::default();
    let mut change = |model: &mut Model, at: usize, count: usize| {
        for _ in 0..count {
            let name = vec![b'a' + random(26) as u8; 1 + random(9) as usize];
            model.name(&db, source, at, (2 + random(5), name));
            let serial = (2 + random(5)) * 1000 + random(12);
            model.inode(&db, source, at, serial, random(0o1000) as u16);
        }
    };
    assert!(db.changed_names(None, 10).unwrap().is_empty());
    assert!(db.changed_inodes(0, 10).unwrap().is_empty());
    change(&mut model, 0, 700);
    for rows in [1, 7, 100, 1_000_000] {
        model.check(&db, rows);
    }
    model.check_counts(&db);
    let whole = db.state().unwrap().uncommitted();
    let capture = db.capture().unwrap();
    assert_eq!(db.state().unwrap().uncommitted(), whole);
    model.check(&db, 100);
    change(&mut model, 1, 400);
    model.check_counts(&db);
    for rows in [1, 7, 100, 1_000_000] {
        model.check(&db, rows);
    }
    // The rows of a Commit that failed go up one by one, and nothing that the
    // Workspace shows changes on the way.
    db.resolve_failed_capture(capture).unwrap();
    let (mut cursor, mut steps) = (MaintenanceCursor::default(), 0);
    while let Some(step) = db.maintain(cursor).unwrap() {
        cursor = step.cursor;
        steps += 1;
        model.check_counts(&db);
        if steps % 5 == 0 {
            model.check(&db, 300);
        }
    }
    assert!(steps > 100, "{steps} steps");
    assert_eq!(db.state().unwrap().consolidating, None);
    model.check(&db, 100);
    model.check_counts(&db);
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    assert_ne!(db.state().unwrap().uncommitted(), (0, 0));
    db.install(capture, [3; 32]).unwrap();
    assert_eq!(db.state().unwrap().uncommitted(), (0, 0));
    assert!(db.changed_names(Some((1, &[7; 256])), 1).is_err());
}

fn change(db: &Overlay, source: BaseSource, changes: Changes) {
    let publication = db.apply(source, &changes).unwrap();
    db.reply_attempted(publication).unwrap();
}

fn bind(parent: u64, name: &str, serial: u64) -> DirectoryEntryChange {
    DirectoryEntryChange {
        parent,
        name: name.into(),
        binding: Binding::Bound {
            serial,
            inherited: false,
        },
    }
}

fn file(serial: u64) -> Inode {
    Inode {
        serial,
        kind: InodeKind::File,
        mode: 0o644,
        mtime_seconds: 1,
        mtime_nanoseconds: 2,
        nlink: 1,
        size: 0,
        inherited_cutoff: 0,
        born: 0,
        entries: 0,
    }
}

/// With nothing written since the capture, a refused Commit gives each row
/// back once: the counts stand still at every step, also over files that were
/// removed while they are open.
#[test]
fn the_counts_stand_still_while_untouched_changes_are_given_back() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([4; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let new = |serial| Inode {
        born: 1,
        ..file(serial)
    };
    for serial in 100..112 {
        let made = Changes {
            created: Some(serial),
            inodes: vec![new(serial)],
            directory_entries: vec![bind(1, &format!("file-{serial}"), serial)],
            ..Changes::default()
        };
        change(&db, source, made);
    }
    for serial in 100..103 {
        kernel_open_file(&db, serial, &new(serial), true);
        let mut name = bind(1, &format!("file-{serial}"), serial);
        name.binding = Binding::Removed { inherited: false };
        let removed = Changes {
            detached: Some(serial),
            inodes: vec![Inode {
                nlink: 0,
                ..new(serial)
            }],
            directory_entries: vec![name],
            ..Changes::default()
        };
        change(&db, source, removed);
    }
    db.release_base_source(source).unwrap();
    let whole = db.state().unwrap().uncommitted();
    assert_eq!(whole, (12, 9));

    let capture = db.capture().unwrap();
    db.resolve_failed_capture(capture).unwrap();
    let (mut cursor, mut steps) = (MaintenanceCursor::default(), 0);
    while db.state().unwrap().consolidating.is_some() {
        assert_eq!(db.state().unwrap().uncommitted(), whole, "step {steps}");
        cursor = db.maintain(cursor).unwrap().unwrap().cursor;
        steps += 1;
    }
    assert!(steps >= 12, "{steps} steps");
}

/// The other live generation supplies a missing kind inside the window query
/// without per-name `LAYERS` statements, same-generation rows still win, and
/// whiteouts return `None` with zero full-table scans (#1959).
#[test]
fn changed_name_kinds_cross_generations_without_per_name_queries() {
    use layerfs_overlay::StatementKind;
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([5; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    change(
        &db,
        source,
        Changes {
            directory_entries: vec![bind(1, "fallback", 101), bind(1, "same", 100)],
            ..Changes::default()
        },
    );
    change(
        &db,
        source,
        Changes {
            directory_entries: vec![DirectoryEntryChange {
                parent: 1,
                name: "whiteout".into(),
                binding: Binding::Removed { inherited: true },
            }],
            ..Changes::default()
        },
    );
    change(
        &db,
        source,
        Changes {
            inodes: vec![
                Inode {
                    kind: InodeKind::Directory,
                    mode: 0o755,
                    ..file(100)
                },
                Inode {
                    kind: InodeKind::Symlink,
                    mode: 0o777,
                    ..file(102)
                },
            ],
            ..Changes::default()
        },
    );
    let capture = db.capture().unwrap();
    change(
        &db,
        source,
        Changes {
            directory_entries: vec![bind(1, "active_to_sealed", 102)],
            ..Changes::default()
        },
    );
    change(
        &db,
        source,
        Changes {
            inodes: vec![file(100), file(101)],
            ..Changes::default()
        },
    );
    let before = db.diagnostics();
    let names = db.changed_names(None, CHANGED_ROWS).unwrap();
    let kinds: std::collections::BTreeMap<String, Option<InodeKind>> = names
        .into_iter()
        .map(|(entry, kind)| (String::from_utf8(entry.name).unwrap(), kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("active_to_sealed".to_owned(), Some(InodeKind::Symlink)),
            ("fallback".to_owned(), Some(InodeKind::File)),
            ("same".to_owned(), Some(InodeKind::Directory)),
            ("whiteout".to_owned(), None),
        ]
        .into_iter()
        .collect()
    );
    let work = db.diagnostics().since(&before);
    assert_eq!(work.statements[StatementKind::Inode as usize].attempts, 0);
    assert_eq!(work.statements[StatementKind::Capture as usize].attempts, 2);
    assert_eq!(
        work.statements
            .iter()
            .map(|s| s.fullscan_steps)
            .sum::<u64>(),
        0
    );
    db.resolve_failed_capture(capture).unwrap();
}

/// A directory of the base that was moved has no changed name below it, and no
/// row of its own that would tell what it is. The pass over the names keeps it,
/// and leaves out the files, also when so many places of the inode table
/// changed that the marks are used up.
#[test]
fn a_pass_over_the_names_keeps_a_moved_directory_and_no_file() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([2; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let moved = Changes {
        directory_entries: vec![bind(1, "moved", 50)],
        moved_directory: Some((50, 1)),
        ..Changes::default()
    };
    change(&db, source, moved);
    for serial in 100..100 + 3 * FOLDER_ROWS as u64 {
        let made = Changes {
            directory_entries: vec![bind(1 + serial % 3, &format!("file-{serial}"), serial)],
            inodes: vec![file(serial)],
            ..Changes::default()
        };
        change(&db, source, made);
    }
    let names = |down| {
        let (mut names, mut next, mut windows) = (Vec::new(), None, 0);
        loop {
            let window = (db.changed_folders(next.as_ref(), down, &[107].into())).unwrap();
            names.extend(window.names.into_iter().map(|link| link.serial));
            windows += 1;
            next = window.next;
            if next.is_none() {
                return (names, windows);
            }
        }
    };
    assert_eq!(names(false), (vec![50, 107], 4));
    assert_eq!(names(true), (vec![107, 50], 4));
    for place in 1..=4_100 {
        let changed = Changes {
            inodes: vec![file(place * 1_000_000)],
            ..Changes::default()
        };
        change(&db, source, changed);
    }
    assert_eq!(names(false), (vec![50, 107], 4));
    assert_eq!(names(true), (vec![107, 50], 4));
    db.release_base_source(source).unwrap();
}
