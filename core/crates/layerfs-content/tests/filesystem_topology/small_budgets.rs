//! What an update gives does not hang on the ordering budget. A small one keeps
//! few records of the base at hand and drops them in the middle of an update:
//! what was at hand is then asked for again, and the answer is the same.

use crate::support;

use layerfs_content::filesystem::{FilesystemResources, FilesystemResult, FilesystemRootId};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::{ContentResult, ObjectId};
use support::filesystem::TreeStore;
use support::topology::{update_backed, update_resident, Rowset, Shape, Tree, ROOT};

const BUDGETS: [u64; 5] = [4 << 10, 8 << 10, 16 << 10, 32 << 10, 64 << 10];

/// The new root, or the refusal, and every object that was offered.
type Answer = (Result<FilesystemRootId, String>, Vec<ObjectId>);

fn answer(result: &ContentResult<FilesystemResult>, offered: &TreeStore) -> Answer {
    let mut objects: Vec<ObjectId> = offered.order().iter().map(|(id, _)| *id).collect();
    objects.sort_unstable();
    objects.dedup();
    let root = result.as_ref().map(|result| result.root);
    (root.map_err(|refusal| format!("{refusal:?}")), objects)
}

/// What one update gives with records, and without.
fn answers(tree: &Tree, rows: &Rowset, ordering_bytes: u64) -> [Answer; 2] {
    let resources = FilesystemResources {
        ordering_bytes,
        ..FilesystemResources::default()
    };
    let backed = update_backed(tree, rows, resources);
    let (resident, offered) = update_resident(tree, rows, resources);
    [
        answer(&backed.result, &backed.emitted),
        answer(&resident, &offered),
    ]
}

#[test]
fn new_files_with_gaps_between_their_serials_need_no_larger_budget() {
    let mut shape = Shape::new();
    let docs = shape.dir(ROOT, "docs");
    shape.file(docs, "old");
    let tree = shape.build();
    for files in [1, 2, 5, 10, 20, 40, 64, 65, 130, 200] {
        for step in [1, 2, 3, 7] {
            let mut rows = Rowset::new();
            for at in 0..files {
                let serial = 1_000 + at * step;
                rows = rows.fresh(serial, InodeKind::RegularFile).bind(
                    docs,
                    &format!("new-{at:03}"),
                    serial,
                );
            }
            let large = answers(&tree, &rows, 64 << 20);
            assert!(large[0].0.is_ok(), "{files} files, step {step}: {large:?}");
            assert_eq!(large[0], large[1]);
            for budget in BUDGETS {
                let small = answers(&tree, &rows, budget);
                assert_eq!(small, large, "{files} files, step {step}, {budget} bytes");
            }
        }
    }
}

/// Names of new files, with gaps between their serials, among names of stored
/// ones that move, go or get one more name, and a few new folders.
#[test]
fn a_mixed_update_gives_the_same_under_every_budget() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below as u64) as usize
    };
    for case in 0..100 {
        let mut shape = Shape::new();
        let mut folders = vec![ROOT];
        folders.extend(["a", "b", "c"].map(|name| shape.dir(ROOT, name)));
        let mut rows = Rowset::new();
        for at in 0..100 {
            let (from, to) = (folders[random(4)], folders[random(4)]);
            let name = format!("{at:02}");
            let file = shape.file(from, &name);
            rows = match random(10) {
                0 => rows.unbind(from, &name),
                1 => (rows.unbind(from, &name)).bind(to, &format!("{at:02}-moved"), file),
                2 => rows.bind(to, &format!("{at:02}-also"), file),
                _ => rows,
            };
        }
        let tree = shape.build();
        let (mut next, gap) = (tree.next, random(4) + 1);
        for _ in 0..random(100) {
            next += random(gap) as u64;
            let name = format!("{:02}-new-{next}", random(100));
            rows = match random(8) {
                0 => rows.fresh(next, InodeKind::Symlink),
                _ => rows.fresh(next, InodeKind::RegularFile),
            };
            rows = rows.bind(folders[random(4)], &name, next);
            next += 1;
        }
        for _ in 0..random(3) {
            next += random(gap) as u64;
            let name = format!("{:02}-folder-{next}", random(100));
            rows = rows.mkdir(folders[random(4)], &name, next);
            next += 1;
        }
        let large = answers(&tree, &rows, 64 << 20);
        assert!(large[0].0.is_ok(), "case {case}: {large:?}");
        assert_eq!(large[0], large[1]);
        for budget in BUDGETS {
            let small = answers(&tree, &rows, budget);
            assert_eq!(small, large, "case {case}, {budget} bytes");
        }
    }
}
