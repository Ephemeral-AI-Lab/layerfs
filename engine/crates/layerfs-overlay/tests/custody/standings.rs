//! Which bindings known from elsewhere hold in the current view, and what the
//! kernel's own links tell of the directories above a change.
use crate::support::fixture::Temp;
use layerfs_overlay::*;

fn directory(serial: u64, nlink: u64) -> Inode {
    Inode {
        serial,
        kind: InodeKind::Directory,
        mode: 0o755,
        mtime_seconds: 0,
        mtime_nanoseconds: 0,
        nlink,
        size: 0,
        inherited_cutoff: 0,
        born: 0,
        entries: 0,
        subdirs: 0,
    }
}
fn link(serial: u64, parent: u64, name: &str) -> KernelLink {
    KernelLink {
        serial,
        parent,
        name: name.into(),
    }
}
/// The kernel looks up a directory of the base.
fn look_up(db: &Overlay, mount: KernelMount, link: &KernelLink) {
    let found = db.observe_kernel_visit(mount, link.parent, None, Some(&link.name), |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(directory(link.serial, 1)),
            value: (),
        })
    });
    found.result.unwrap();
}
fn change(db: &Overlay, source: BaseSource, entries: &[(&KernelLink, bool, bool)], rest: Changes) {
    let directory_entries = (entries.iter())
        .map(|(link, bound, inherited)| DirectoryEntryChange {
            parent: link.parent,
            name: link.name.clone(),
            binding: if *bound {
                Binding::Bound {
                    serial: link.serial,
                    inherited: *inherited,
                }
            } else {
                Binding::Removed {
                    inherited: *inherited,
                }
            },
        })
        .collect();
    let changes = Changes {
        directory_entries,
        ..rest
    };
    let publication = db.apply(source, &changes).unwrap();
    db.reply_attempted(publication).unwrap();
}

#[test]
fn a_binding_stands_until_a_changed_name_takes_it() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([2; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let (a, b, c) = (link(2, 1, "a"), link(3, 2, "b"), link(4, 3, "c"));
    for known in [&a, &b, &c] {
        look_up(&db, mount, known);
    }
    let asked = [a.clone(), b.clone(), c.clone()];
    let found = db.standings(&asked, &[4, 3, 1, 77]).unwrap();
    assert_eq!(found.bindings, [Standing::Inherited; 3]);
    let inherited = |link: &KernelLink| (link.clone(), Standing::Inherited);
    assert_eq!(found.above, [inherited(&c), inherited(&b), inherited(&a)]);
    assert!(found.rest.is_empty());
    assert_eq!(found.state, db.state().unwrap());

    // `b` goes to the root: its old name is lost, not removed, and the kernel
    // follows it.
    let moved = link(3, 1, "x");
    let names = [(&moved, true, false), (&b, false, true)];
    let publish = Changes {
        moved_directory: Some((3, 1)),
        ..Changes::default()
    };
    change(&db, source, &names, publish);
    let found = db.standings(&[b.clone(), moved.clone()], &[4]).unwrap();
    let lost = Standing::Lost {
        removed: false,
        now: None,
    };
    assert_eq!(found.bindings, [lost, Standing::Bound]);
    assert_eq!(found.above, [inherited(&c), (moved, Standing::Bound)]);

    // A removed directory: the kernel's link has no name any more.
    let gone = Changes {
        detached: Some(4),
        inodes: vec![directory(4, 0)],
        ..Changes::default()
    };
    change(&db, source, &[(&c, false, true)], gone);
    let found = db.standings(std::slice::from_ref(&c), &[4]).unwrap();
    let removed = Standing::Lost {
        removed: true,
        now: None,
    };
    assert_eq!(found.bindings, [removed]);
    assert!(found.above.is_empty());
    // Another one in its place: what is there now is told.
    change(
        &db,
        source,
        &[(&link(50, c.parent, "c"), true, true)],
        Changes::default(),
    );
    let found = db.standings(std::slice::from_ref(&c), &[4]).unwrap();
    let removed = Standing::Lost {
        removed: true,
        now: Some(50),
    };
    assert_eq!(found.bindings, [removed]);

    // Sealed by a Commit, all of it stands as it did.
    db.capture().unwrap();
    let found = db.standings(&[a, b, c], &[3]).unwrap();
    assert_eq!(found.bindings, [Standing::Inherited, lost, removed]);
    assert_eq!(found.above.len(), 1);

    // Without a kernel only what the caller brings is known.
    db.revoke_kernel_mount(mount).unwrap();
    let found = db.standings(&[link(2, 1, "a")], &[3]).unwrap();
    assert_eq!(found.bindings, [Standing::Inherited]);
    assert!(found.above.is_empty() && found.rest.is_empty());
    db.release_base_source(source).unwrap();
}

#[test]
fn a_long_climb_ends_at_the_bound_and_goes_on_from_there() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([2; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let deep = 2 * STANDINGS as u64 + 50;
    for serial in 2..=deep {
        look_up(&db, mount, &link(serial, serial - 1, "down"));
    }
    let (mut open, mut links, mut jobs) = (vec![deep, 5], Vec::new(), 0);
    while !open.is_empty() {
        let found = db.standings(&[], &open).unwrap();
        assert!(found.above.len() <= STANDINGS);
        links.extend(found.above.iter().map(|(link, _)| link.serial));
        open = found.rest;
        open.retain(|serial| !links.contains(serial));
        jobs += 1;
    }
    links.sort_unstable();
    links.dedup();
    assert_eq!(links, (2..=deep).collect::<Vec<_>>());
    assert_eq!(jobs, 3);
    let many = vec![link(2, 1, "down"); STANDINGS + 1];
    assert!(db.standings(&many, &[]).is_err());
}
