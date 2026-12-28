//! Projects sharing a directory page can bind its serials to different kinds.
use crate::common;
use crate::harness;
use common::{metadata, name, Fixture, Store};
use harness::{create, link, rmdir, unlink, Bench, T1, T2};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, InodeScope, InodeUpdate, SymlinkTarget,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{FinalizedConsumer, ObjectId};
use layerfs_vfs::{Operation, ViewStat};
use std::collections::BTreeMap;

const CACHE: usize = 4 * 1024 * 1024;
/// A content-built root described as inodes and names.
struct Plan {
    store: Store,
    inodes: BTreeMap<u64, InodeValue>,
    names: BTreeMap<u64, BTreeMap<String, u64>>,
}
impl Plan {
    fn new() -> Self {
        Self {
            store: Store::default(),
            inodes: BTreeMap::new(),
            names: BTreeMap::new(),
        }
    }
    fn inode(&mut self, serial: u64, kind: InodeKind, content_root: ObjectId) {
        let metadata_root = metadata(&self.store, kind);
        self.inodes.insert(
            serial,
            InodeValue {
                kind,
                content_root,
                metadata_root: layerfs_content::object::inode_leaf::InodeMetadata::Root(
                    metadata_root,
                ),
                namespace_ref_count: 0,
            },
        );
    }
    fn directory(&mut self, serial: u64) {
        self.inode(
            serial,
            InodeKind::Directory,
            ObjectId::for_bytes(b"new-directory"),
        );
        self.names.entry(serial).or_default();
    }
    fn symlink(&mut self, serial: u64) {
        let target = SymlinkTarget::new(b"../elsewhere".to_vec())
            .unwrap()
            .finalize()
            .unwrap();
        let root = target.id();
        self.store.clone().accept(target).unwrap();
        self.inode(serial, InodeKind::Symlink, root);
    }
    fn bind(&mut self, parent: u64, child: &str, serial: u64) {
        assert!(self
            .names
            .get_mut(&parent)
            .expect("a declared directory")
            .insert(child.into(), serial)
            .is_none());
    }
    fn build_in(self, scope: InodeScope) -> Fixture {
        let inodes: Vec<_> = self
            .inodes
            .iter()
            .map(|(serial, value)| InodeUpdate {
                serial: *serial,
                value: *value,
            })
            .collect();
        let directories: Vec<_> = self
            .names
            .iter()
            .map(|(parent, names)| DirectoryUpdate {
                parent: *parent,
                changes: names
                    .iter()
                    .map(|(child, serial)| (name(child), Some(*serial)))
                    .collect(),
            })
            .collect();
        let new: Vec<u64> = self.inodes.keys().copied().collect();
        let mut sink = self.store.clone();
        let mut objects = FilesystemObjects::new(&self.store, &mut sink);
        let root = build_filesystem(
            &mut objects,
            &FilesystemInput {
                base: None,
                scope,
                root_serial: 1,
                directories: &directories,
                inodes: &inodes,
                new_inodes: &new,
                resources: FilesystemResources::default(),
            },
            None,
        )
        .unwrap()
        .root;
        Fixture {
            store: self.store,
            root,
            scope,
            bytes: Vec::new(),
        }
    }
}
fn listed(b: &Bench, serial: u64) -> u64 {
    b.list(serial)
        .0
        .iter()
        .filter(|(_, child)| b.stat(*child).unwrap().kind == InodeKind::Directory)
        .count() as u64
}
#[track_caller]
fn counts(b: &Bench, expected: &[(u64, u64)]) {
    for (serial, expected) in expected {
        assert_eq!(b.stat(*serial).unwrap().kind, InodeKind::Directory);
        assert_eq!(listed(b, *serial), *expected, "listing of {serial}");
    }
}
fn made(b: &Bench, operation: Operation) -> ViewStat {
    b.applied(operation, T1).expect("the new inode's stat")
}
fn numbered_alike(seed: u8, directories: bool) -> Fixture {
    let mut plan = Plan::new();
    plan.directory(1);
    plan.directory(2);
    plan.bind(1, "links", 2);
    for (child, serial) in [("x", 3), ("y", 4)] {
        if directories {
            plan.directory(serial);
        } else {
            plan.symlink(serial);
        }
        plan.bind(2, child, serial);
    }
    plan.build_in(scope_for_seed([seed; 32]))
}
#[test]
fn a_shared_page_keeps_each_projects_child_kinds_and_removals_independent() {
    let root = |b: &Bench| {
        let base = b.workspace.base().unwrap();
        base.inode(2).unwrap().value.content_root
    };
    // Whichever project is read first, each lookup sees its own inode table.
    for first in [true, false] {
        let a = Bench::over("links-scope-a", numbered_alike(21, first), CACHE);
        let b = numbered_alike(22, !first);
        let b = Bench::sharing("links-scope-b", b, a.cache.clone());
        assert_eq!(root(&a), root(&b), "one directory page in both projects");
        for (bench, directories) in [(&a, first), (&b, !first)] {
            counts(bench, &[(2, if directories { 2 } else { 0 })]);
        }
        for (bench, directories) in [(&a, first), (&b, !first)] {
            for child in ["x", "y"] {
                let removal = if directories { rmdir } else { unlink };
                bench.applied(removal(2, child), T1);
            }
            bench.applied(rmdir(1, "links"), T1);
        }
    }
}

/// Shared page, different inode scopes. Mutate a linked file of one project
/// through both names, and check the folder counts of both after each step.
#[test]
fn seeded_project_counts_and_link_edits() {
    for seed in [31u8, 79] {
        let a = Bench::over("seed-dirs", numbered_alike(seed, true), CACHE);
        let b = Bench::sharing(
            "seed-links",
            numbered_alike(seed + 1, false),
            a.cache.clone(),
        );
        let file = made(&a, create(1, "data")).serial;
        a.applied(link(file, 1, "alias"), T1);
        let mut expected = vec![seed; 128];
        a.applied(harness::write(file, 0, &expected), T1);
        let mut state = u64::from(seed);
        for step in 0..8 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let size = (state >> 56) as usize;
            let mode = 0o600 | ((state >> 32) as u32 & 0o077);
            let alias = a.lookup(1, "alias").unwrap().serial;
            assert_eq!(alias, file);
            assert_eq!(a.stat(alias).unwrap().namespace_refs, 2);
            a.applied(
                Operation::SetAttributes {
                    serial: alias,
                    mode: Some(mode),
                    mtime: None,
                    size: Some(size as u64),
                },
                T2,
            );
            expected.resize(size, 0);
            assert_eq!(a.content(file), expected, "seed {seed} step {step}");
            assert_eq!(a.stat(file).unwrap().metadata.mode, mode);
            counts(&a, &[(2, 2)]);
            counts(&b, &[(2, 0)]);
        }
    }
}
