//! The merge time stamp of a divergent Branch merge with `/.lww` rules,
//! through the public API. Pass 2 restamps the files `ours` changed that the
//! result keeps; it co-walks three inode differences in serial order instead
//! of looking each file up. An oracle rebuilt from the public `compare`
//! functions, with pass 2 done by those lookups, must give every merge the
//! same times; the read counts pin that the stamp looks no file up, and that
//! its requests follow windows of folders and files ([`folders`]).

mod cost;
#[path = "../support/edits.rs"]
#[allow(dead_code)]
mod edits;
mod folders;
mod model;
mod oracle;
mod workspace;

use layerfs_content::merge::Rules;

use model::{
    base_model, merged, mutate, rule_sets, take, Body, Model, Node, Rng, Store, DIRECTORIES, ROOT,
    TEXTS,
};
use oracle::{check, Seen};

const CASES: u64 = 1_000;

/// Small random three-way merges, both orientations, four rule sets.
#[test]
fn generated_merges_stamp_what_the_lookups_stamped() {
    let (mut seen, mut compared, mut refused) = (Seen::default(), 0, 0);
    for seed in 0..CASES {
        let store = Store::default();
        store.lengths.set(seed % 2 == 1);
        let mut rng = Rng(seed);
        let mut next = ROOT;
        let base = base_model(&mut rng, &mut next);
        let (mut ours, mut theirs) = (base.clone(), base.clone());
        // Both sides give some files the same bytes, at the same or other
        // times.
        for _ in 0..rng.below(3) {
            let files = base.paths_where(|node| matches!(node.body, Body::File(_)));
            if let Some(path) = rng.pick(&files) {
                let serial = base.paths[path];
                let bytes = rng.pick(&TEXTS).expect("texts").to_vec();
                let later = if rng.chance(50) { 1_600 } else { 1_700 };
                for (side, mtime) in [(&mut ours, 1_600), (&mut theirs, later)] {
                    let node = side.nodes.get_mut(&serial).expect("node");
                    node.body = Body::File(bytes.clone());
                    node.mtime = (mtime, 0);
                }
            }
        }
        // Interleaved, so the sides' new serials interleave too.
        for _ in 0..(2 + rng.below(12)) {
            let side = if rng.chance(50) {
                &mut ours
            } else {
                &mut theirs
            };
            mutate(side, &mut rng, &mut next);
        }
        let [base, ours, theirs] = [&base, &ours, &theirs].map(|model| model.build(&store));
        for (left, right) in [(ours, theirs), (theirs, ours)] {
            let Ok(result) = merged(&store, base, left, right, &mut next) else {
                refused += 1;
                continue;
            };
            for derived in &rule_sets() {
                let case = format!("seed {seed}, rules {derived:?}");
                seen.add(check(
                    &store,
                    [base, left, right, result],
                    derived.as_ref(),
                    &case,
                ));
                compared += 1;
            }
        }
    }
    eprintln!("ORACLE compared={compared} refused={refused} {seen:?}");
    assert!(refused * 10 <= CASES * 2, "{refused} merges refused");
    assert!(seen.all(), "a branch of pass 2 was never reached: {seen:?}");
}

/// Thousands of files over many inode leaves, both sides changing serials
/// spread through the whole table, some to the same bytes, and new serials
/// alternating between the sides: the co-walk's probes seek across pages.
#[test]
fn merges_across_many_pages_stamp_what_the_lookups_stamped() {
    let (mut seen, mut compared, mut refused) = (Seen::default(), 0, 0);
    let rules = Rules::of(&["node_modules".to_owned(), "*.o".to_owned()]);
    for (ours_every, theirs_every) in [(7, 11), (5, 3), (13, 17)] {
        let store = Store::default();
        let mut next = ROOT;
        let mut base = Model::new();
        for directory in DIRECTORIES {
            base.add(directory, take(&mut next), Node::directory());
        }
        for index in 0..3_000 {
            let directory = DIRECTORIES[index % DIRECTORIES.len()];
            let name = if index % 4 == 0 {
                format!("m{index}.o")
            } else {
                format!("f{index}.txt")
            };
            base.add(
                &format!("{directory}/{name}"),
                take(&mut next),
                Node::file(TEXTS[index % TEXTS.len()], 1_000),
            );
        }
        let (mut ours, mut theirs) = (base.clone(), base.clone());
        let files: Vec<(String, u64)> = base
            .paths
            .iter()
            .filter(|(_, serial)| matches!(base.nodes[serial].body, Body::File(_)))
            .map(|(path, serial)| (path.clone(), *serial))
            .collect();
        for (index, (path, serial)) in files.iter().enumerate() {
            let write = |side: &mut Model, text: String, mtime: i64| {
                side.nodes
                    .insert(*serial, Node::file(text.as_bytes(), mtime));
            };
            if index % ours_every == 0 {
                write(&mut ours, format!("ours {index}\n"), 1_500);
            }
            if index % theirs_every == 0 {
                write(&mut theirs, format!("theirs {index}\n"), 1_600);
            }
            if index % 19 == 0 {
                write(&mut ours, format!("same {index}\n"), 1_550);
                write(&mut theirs, format!("same {index}\n"), 1_550);
            }
            // Theirs links a file ours edited: the result keeps ours' bytes
            // with another reference count.
            if index % 29 == 0 {
                write(&mut ours, format!("linked {index}\n"), 1_500);
                theirs.add_link(&format!("docs/l{index}"), *serial);
            }
            if index % 23 == 0 {
                ours.unbind(path);
            }
        }
        for index in 0..400 {
            let side = if index % 2 == 0 {
                &mut ours
            } else {
                &mut theirs
            };
            let serial = take(&mut next);
            let directory = DIRECTORIES[index % DIRECTORIES.len()];
            let name = if index % 3 == 0 {
                format!("n{serial}.o")
            } else {
                format!("n{serial}.txt")
            };
            side.add(
                &format!("{directory}/{name}"),
                serial,
                Node::file(format!("new {serial}\n").as_bytes(), 1_700),
            );
        }
        let [base, ours, theirs] = [&base, &ours, &theirs].map(|model| model.build(&store));
        for (left, right) in [(ours, theirs), (theirs, ours)] {
            let Ok(result) = merged(&store, base, left, right, &mut next) else {
                refused += 1;
                continue;
            };
            let case = format!("every {ours_every} / {theirs_every}");
            seen.add(check(
                &store,
                [base, left, right, result],
                Some(&rules),
                &case,
            ));
            compared += 1;
        }
    }
    eprintln!("WIDE ORACLE compared={compared} refused={refused} {seen:?}");
    assert!(compared >= 4, "{refused} of 6 merges refused");
    assert!(seen.all(), "a branch of pass 2 was never reached: {seen:?}");
}
