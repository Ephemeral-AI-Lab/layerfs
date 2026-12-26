//! Topology and identity validation: what the operation must refuse.
//!
//! Every check here runs before a result is promised: root invariants, identity
//! reuse, multiple parents, a root not declared new and a header for a directory
//! the base does not hold. Cycles, dropped parents and caller-asserted counts are
//! checked in `backed.rs`, on the resident route as well.

use crate::support;

use layerfs_content::filesystem::{
    build_filesystem, DirectoryUpdate, FilesystemInput, FilesystemRoot, InodeUpdate, LogicalPath,
    PathName,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{ContentError, ObjectId};
use support::filesystem::{resources, synthetic, value, with_objects, Session, TreeStore};

fn name(value: &str) -> PathName {
    PathName::new(value).expect("name")
}

fn directory(content: &str) -> InodeValue {
    value(
        InodeKind::Directory,
        synthetic(content),
        synthetic("topology/meta"),
    )
}

fn regular(content: &str) -> InodeValue {
    value(
        InodeKind::RegularFile,
        synthetic(content),
        synthetic("topology/meta"),
    )
}

/// Builds `/d/e` as a fresh tree and returns the session with both serials.
fn nested() -> (Session, u64, u64, u64) {
    let mut session = Session::new(1).expect("empty");
    let d = session.allocate();
    let e = session.allocate();
    let f = session.allocate();
    session
        .apply(
            &[
                DirectoryUpdate {
                    parent: 1,
                    changes: vec![(name("d"), Some(d))],
                },
                DirectoryUpdate {
                    parent: d,
                    changes: vec![(name("e"), Some(e)), (name("f"), Some(f))],
                },
                DirectoryUpdate {
                    parent: e,
                    changes: Vec::new(),
                },
            ],
            &[
                InodeUpdate {
                    serial: d,
                    value: directory("unused"),
                },
                InodeUpdate {
                    serial: e,
                    value: directory("unused"),
                },
                InodeUpdate {
                    serial: f,
                    value: regular("content/f"),
                },
            ],
            &[d, e, f],
        )
        .expect("nested tree");
    (session, d, e, f)
}

#[test]
fn the_root_stays_a_zero_count_directory() {
    let mut session = Session::new(1).expect("empty");
    let d = session.allocate();
    // Binding the root under another directory would give it a binding.
    let outcome = session.apply(
        &[DirectoryUpdate {
            parent: d,
            changes: vec![(name("root"), Some(1))],
        }],
        &[
            InodeUpdate {
                serial: 1,
                value: directory("unused"),
            },
            InodeUpdate {
                serial: d,
                value: directory("unused"),
            },
        ],
        &[d],
    );
    assert!(matches!(
        outcome,
        Err(ContentError::InvalidRecord("root directory binding"))
    ));

    // A root inode that is not a directory cannot be built at all.
    let mut store = TreeStore::new();
    let input = FilesystemInput {
        base: None,
        scope: layerfs_content::filesystem::scope_for_seed([0x22; 32]),
        root_serial: 1,
        directories: &[DirectoryUpdate {
            parent: 1,
            changes: Vec::new(),
        }],
        inodes: &[InodeUpdate {
            serial: 1,
            value: regular("content/root"),
        }],
        new_inodes: &[1],
        resources: resources(),
    };
    let outcome = with_objects(&mut store, |objects| {
        build_filesystem(objects, &input, None)
    });
    assert!(matches!(
        outcome,
        Err(ContentError::InvalidRecord("root inode kind"))
    ));
}

#[test]
fn a_reused_identity_is_refused() {
    let (mut session, d, _e, _f) = nested();
    let outcome = session.apply(
        &[DirectoryUpdate {
            parent: d,
            changes: vec![(name("again"), Some(d))],
        }],
        &[],
        &[d],
    );
    if std::env::var("LAYERFS_DEBUG").is_ok() {
        eprintln!("reused identity outcome: {outcome:?}");
    }
    assert!(matches!(
        outcome,
        Err(ContentError::InvalidRecord("reused inode serial"))
    ));
}

#[test]
fn a_directory_or_symlink_cannot_have_two_parents() {
    let (mut session, d, e, _f) = nested();
    let outcome = session.apply(
        &[
            DirectoryUpdate {
                parent: 1,
                changes: vec![(name("second"), Some(e))],
            },
            DirectoryUpdate {
                parent: d,
                changes: vec![(name("e"), Some(e))],
            },
        ],
        &[InodeUpdate {
            serial: e,
            value: directory("unused"),
        }],
        &[],
    );
    assert!(matches!(
        outcome,
        Err(ContentError::InvalidRecord("multiple parents"))
    ));
}

#[test]
fn a_foreign_scope_or_profile_is_refused() {
    let (session, _d, _e, _f) = nested();
    let canonical = session.store.canonical(session.root).expect("root bytes");
    let root = FilesystemRoot::decode(canonical).expect("decode");
    let foreign = FilesystemRoot::new(
        ObjectId::for_bytes(b"layerfs/namespace-profile/not-this-one"),
        root.scope(),
        1,
        root.inode_table(),
    );
    assert!(matches!(
        foreign,
        Err(ContentError::UnsupportedProfile { .. })
    ));
    let mut bytes = canonical.to_vec();
    bytes[13 + 12] ^= 0x40;
    assert!(matches!(
        FilesystemRoot::decode(&bytes),
        Err(ContentError::UnsupportedProfile { .. })
    ));
    // A root whose scope is not the one the caller declares is refused.
    let mut session = session;
    let input = FilesystemInput {
        base: Some(layerfs_content::filesystem::FilesystemRootId(session.root)),
        scope: layerfs_content::filesystem::scope_for_seed([0x99; 32]),
        root_serial: 1,
        directories: &[],
        inodes: &[],
        new_inodes: &[],
        resources: resources(),
    };
    let outcome = with_objects(&mut session.store, |objects| {
        layerfs_content::filesystem::update_filesystem(objects, &input, None)
    });
    assert!(matches!(outcome, Err(ContentError::ScopeMismatch { .. })));
}

/// Builds `/link` and a directory `holder`, which the root binds only when asked.
///
/// Left unbound, `holder` is declared new with a header and nothing holds it,
/// so the base drops it and no later update can name it.
fn symlink_tree(bind_holder: bool) -> (Session, u64, u64) {
    let mut session = Session::new(1).expect("empty");
    let link = session.allocate();
    let holder = session.allocate();
    let link_value = value(
        InodeKind::Symlink,
        synthetic("topology/symlink-target"),
        synthetic("topology/meta"),
    );
    let mut root = Vec::new();
    if bind_holder {
        root.push((name("holder"), Some(holder)));
    }
    root.push((name("link"), Some(link)));
    session
        .apply(
            &[
                DirectoryUpdate {
                    parent: 1,
                    changes: root,
                },
                DirectoryUpdate {
                    parent: holder,
                    changes: Vec::new(),
                },
            ],
            &[
                InodeUpdate {
                    serial: link,
                    value: link_value,
                },
                InodeUpdate {
                    serial: holder,
                    value: directory("unused"),
                },
            ],
            &[link, holder],
        )
        .expect("symlink tree");
    (session, link, holder)
}

/// Restates `/link` and binds the same symlink twice more.
fn bind_the_symlink_again(
    session: &mut Session,
    link: u64,
    holder: u64,
) -> layerfs_content::ContentResult<layerfs_content::filesystem::FilesystemResult> {
    session.apply(
        &[
            DirectoryUpdate {
                parent: 1,
                changes: vec![(name("link"), Some(link)), (name("second"), Some(link))],
            },
            DirectoryUpdate {
                parent: holder,
                changes: vec![(name("third"), Some(link))],
            },
        ],
        &[],
        &[],
    )
}

#[test]
fn a_base_resident_symlink_can_share_one_serial_between_three_names() {
    // Both named parents are stored, reachable directories. The final count
    // comes from all three names, not the caller's inode value.
    let (mut session, link, holder) = symlink_tree(true);
    bind_the_symlink_again(&mut session, link, holder).expect("symlink aliases");
    let mut read = session.read().unwrap();
    for path in ["link", "second", "holder/third"] {
        let resolved = read.resolve(&LogicalPath::new(path).unwrap()).unwrap();
        assert_eq!(resolved.serial, link);
        assert_eq!(resolved.value.namespace_ref_count, 3);
    }
}

#[test]
fn a_header_for_a_directory_the_base_dropped_is_a_missing_inode() {
    // The fixture `a_base_resident_symlink_cannot_gain_a_second_parent` had
    // before R4: `holder` was never bound, so the base holds no such directory.
    // The symlink's second parent is now decided by its derived count, after
    // the directory merge, so the header naming an absent directory is refused
    // first, where the old same-batch check answered `multiple parents`.
    let (mut session, link, holder) = symlink_tree(false);
    let before = session.store.len();
    let outcome = bind_the_symlink_again(&mut session, link, holder);
    assert!(
        matches!(
            outcome,
            Err(ContentError::InvalidRecord("missing base inode"))
        ),
        "a header for a directory the base does not hold: {outcome:?}"
    );
    assert_eq!(session.store.len(), before, "nothing is offered");
}

#[test]
fn a_build_whose_root_is_not_declared_new_is_refused_up_front() {
    // The root is allocated like any other inode. Without the declaration the
    // operation would reach an absent base with a placeholder identity and fail
    // later with a provider error instead of a precondition failure.
    let mut store = TreeStore::new();
    let input = FilesystemInput {
        base: None,
        scope: layerfs_content::filesystem::scope_for_seed([0x33; 32]),
        root_serial: 1,
        directories: &[DirectoryUpdate {
            parent: 1,
            changes: Vec::new(),
        }],
        inodes: &[InodeUpdate {
            serial: 1,
            value: directory("unused"),
        }],
        new_inodes: &[],
        resources: resources(),
    };
    let outcome = with_objects(&mut store, |objects| {
        build_filesystem(objects, &input, None)
    });
    assert!(
        matches!(
            outcome,
            Err(ContentError::InvalidRecord("root inode allocation"))
                | Err(ContentError::InvalidRecord("root inode value"))
        ),
        "an undeclared root must be refused before any object is read: {outcome:?}"
    );
}

#[test]
fn a_dropped_directory_emits_no_page_of_its_own() {
    // The root binds `dead` and drops it again in the same final-state batch,
    // and binds a surviving regular file beside it. The dropped directory ends
    // with no parent, so nothing can hold it: no page is built for it, and it
    // never enters the reduction at all.
    let mut session = Session::new(1).expect("empty");
    let dead = session.allocate();
    let file = session.allocate();
    let before = session.store.len();
    let result = session
        .apply(
            &[
                DirectoryUpdate {
                    parent: 1,
                    changes: vec![(name("dead"), None), (name("f"), Some(file))],
                },
                DirectoryUpdate {
                    parent: dead,
                    changes: Vec::new(),
                },
            ],
            &[
                InodeUpdate {
                    serial: dead,
                    value: directory("unused"),
                },
                InodeUpdate {
                    serial: file,
                    value: regular("content/f"),
                },
            ],
            &[dead, file],
        )
        .expect("a dropped empty directory is not an error");
    assert_eq!(
        result.counters.directory_updates, 1,
        "only the root's own update is merged"
    );
    assert_eq!(
        result.counters.references.rows_touched, 2,
        "two rows: the root directory and the file beside the dropped directory"
    );
    let emitted = session.store.len() - before;
    // Three objects: the rebuilt root directory, the inode table and the root.
    assert_eq!(
        emitted, 3,
        "a directory the batch drops contributes no page: {emitted} objects emitted"
    );
    let mut read = session.read().expect("reader");
    assert!(read.stat(&LogicalPath::new("f").unwrap()).is_ok());
    assert!(matches!(
        read.stat(&LogicalPath::new("dead").unwrap()),
        Err(ContentError::PathNotFound)
    ));
}

#[test]
fn a_permutation_of_65_directory_bindings_is_one_linear_walk() {
    let mut session = Session::new(1).expect("empty");
    let serials: Vec<u64> = (0..65).map(|_| session.allocate()).collect();
    let mut directories = vec![DirectoryUpdate {
        parent: 1,
        changes: serials
            .iter()
            .enumerate()
            .map(|(index, serial)| (name(&format!("d{index:03}")), Some(*serial)))
            .collect(),
    }];
    directories.extend(serials.iter().map(|serial| DirectoryUpdate {
        parent: *serial,
        changes: Vec::new(),
    }));
    let values: Vec<InodeUpdate> = serials
        .iter()
        .map(|serial| InodeUpdate {
            serial: *serial,
            value: directory("unused"),
        })
        .collect();
    session
        .apply(&directories, &values, &serials)
        .expect("base");
    let rotated = DirectoryUpdate {
        parent: 1,
        changes: (0..65)
            .map(|index| {
                (
                    name(&format!("d{index:03}")),
                    Some(serials[(index + 1) % 65]),
                )
            })
            .collect(),
    };
    let result = session.apply(&[rotated], &[], &[]).expect("permutation");
    let work = result.counters.validation;
    // 65 stored directories each take a name another one had: 65 placements
    // under the root, one header and 65 names classified.
    assert_eq!((work.placements, work.peak_window_rows), (65, 66));
    // Every placement names the root, so each walk is one step.
    assert_eq!(work.ancestry_steps, 65);
    // No placement lands under a stored directory other than the root, so no
    // parent is scanned and no base directory is listed.
    assert_eq!(
        (
            work.in_place_scans,
            work.in_place_rows,
            work.in_place_directories
        ),
        (0, 0, 0)
    );
    assert_eq!(
        (
            work.territory_directories,
            work.territory_entries,
            work.entries_examined
        ),
        (0, 0, 0)
    );
}
