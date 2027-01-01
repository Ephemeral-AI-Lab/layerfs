//! Real kernel mounts: after random work, which takes old names again often,
//! the list of changes is what a full comparison of the mounted tree with the
//! tree of its Commit gives, while a Commit runs, after one failed and when the
//! kernel forgot the folders. A list may lack a change only when it says so.
#![cfg(target_os = "linux")]
use crate::changed_names::Mounted;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

/// What a change to a file or folder may alter, its links apart.
#[derive(Clone, PartialEq)]
struct Node {
    folder: bool,
    mode: u32,
    /// Of a file: when it was changed, and its bytes.
    text: Option<(i64, i64, Vec<u8>)>,
}
/// One tree by its inode numbers.
#[derive(Default)]
struct Tree {
    root: u64,
    nodes: BTreeMap<u64, Node>,
    names: BTreeMap<(u64, String), u64>,
}
type Listed = BTreeSet<(String, String, String)>;

impl Tree {
    fn read(root: &Path) -> Self {
        let mut tree = Self {
            root: fs::metadata(root).unwrap().ino(),
            ..Self::default()
        };
        let mut open = vec![root.to_owned()];
        while let Some(at) = open.pop() {
            let facts = fs::symlink_metadata(&at).unwrap();
            let folder = facts.is_dir();
            let node = Node {
                folder,
                mode: facts.mode() & 0o777,
                text: (!folder).then(|| {
                    let text = fs::read(&at).unwrap();
                    (facts.mtime(), facts.mtime_nsec(), text)
                }),
            };
            tree.nodes.insert(facts.ino(), node);
            if folder {
                for entry in fs::read_dir(&at).unwrap() {
                    let entry = entry.unwrap();
                    let name = entry.file_name().into_string().unwrap();
                    let inode = fs::symlink_metadata(entry.path()).unwrap().ino();
                    tree.names.insert((facts.ino(), name), inode);
                    open.push(entry.path());
                }
            }
        }
        tree
    }
    fn links(&self, inode: u64) -> usize {
        self.names.values().filter(|bound| **bound == inode).count()
    }
    /// Where each folder is.
    fn places(&self) -> BTreeMap<u64, (u64, &str)> {
        let folder = |inode: &u64| self.nodes[inode].folder;
        (self.names.iter())
            .filter(|(_, inode)| folder(inode))
            .map(|((parent, name), inode)| (*inode, (*parent, name.as_str())))
            .collect()
    }
    /// Every path but the root's, with its inode.
    fn paths(&self) -> Vec<(String, u64)> {
        let places = [self.places()];
        (self.names.iter())
            .map(|((parent, name), inode)| {
                (
                    format!("{}/{name}", path(self.root, &places, *parent)),
                    *inode,
                )
            })
            .collect()
    }
}
/// The path of a folder: its place in the first tree that has one.
fn path(root: u64, places: &[BTreeMap<u64, (u64, &str)>], folder: u64) -> String {
    let (mut at, mut names) = (folder, Vec::new());
    while at != root {
        let (parent, name) = places.iter().find_map(|places| places.get(&at)).unwrap();
        names.push(*name);
        at = *parent;
    }
    names
        .iter()
        .rev()
        .fold(String::new(), |path, name| path + "/" + name)
}
/// What must be listed of the changes from `base` to `now`, and what may be: a
/// file that was touched and is the same again, or lost a link elsewhere, one
/// more link of a changed file, and the kind of the other one when two removed
/// folders had one path.
fn compared(base: &Tree, now: &Tree, touched: &BTreeSet<u64>) -> (Listed, Listed) {
    let places = [now.places(), base.places()];
    let entry = |path: String, change: &str, node: &Node| {
        let kind = if node.folder { "dir" } else { "file" };
        (path, change.to_owned(), kind.to_owned())
    };
    let (mut must, mut may) = (Listed::new(), Listed::new());
    let exist: BTreeSet<String> = now.paths().into_iter().map(|(path, _)| path).collect();
    let mut gone = BTreeSet::new();
    let names: BTreeSet<_> = base.names.keys().chain(now.names.keys()).collect();
    let mut bound: BTreeMap<u64, Vec<(String, bool)>> = BTreeMap::new();
    for key in names {
        let (had, has) = (base.names.get(key), now.names.get(key));
        let path = format!("{}/{}", path(now.root, &places, key.0), key.1);
        if let Some(inode) = has {
            let names = bound.entry(*inode).or_default();
            names.push((path.clone(), had == has));
        }
        match (had, has) {
            _ if had == has => {}
            // Whoever has the path now is listed, or the folder that has it.
            (Some(_), None) if exist.contains(&path) => {}
            (Some(had), None) => {
                let first = gone.insert(path.clone());
                let listed = if first { &mut must } else { &mut may };
                listed.insert(entry(path, "removed", &base.nodes[had]));
            }
            (had, Some(has)) => {
                let change = if had.is_some() { "modified" } else { "added" };
                must.insert(entry(path, change, &now.nodes[has]));
            }
            (None, None) => unreachable!(),
        }
    }
    for (inode, names) in bound {
        let (Some(then), node) = (base.nodes.get(&inode), &now.nodes[&inode]) else {
            continue;
        };
        // A changed name of the inode is its entry.
        let same = then.mode == node.mode && then.text == node.text;
        if !node.folder && (!same || touched.contains(&inode) || names.len() > 1) {
            for (path, _) in names.iter().filter(|(_, unchanged)| *unchanged) {
                may.insert(entry(path.clone(), "modified", node));
            }
        }
        if names.iter().any(|(_, unchanged)| !unchanged) || (same && node.folder) {
            continue;
        }
        let order = |path: &String| (path.matches('/').count(), path.replace('/', "\0"));
        let first = names.into_iter().map(|(path, _)| path).min_by_key(order);
        let entry = entry(first.unwrap(), "modified", node);
        if !same {
            must.insert(entry);
        } else if touched.contains(&inode) || base.links(inode) != now.links(inode) {
            may.insert(entry);
        }
    }
    (must, may)
}

/// One Workspace under random work, and what it is compared with.
struct History {
    mounted: Mounted,
    seed: u64,
    made: usize,
    base: Tree,
    touched: BTreeSet<u64>,
    /// The lists that were whole, and those that said they lack a change.
    lists: [usize; 2],
}
impl History {
    fn below(&mut self, limit: usize) -> usize {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        (self.seed % limit as u64) as usize
    }
    /// One change of a random kind; one that the filesystem refuses, such as
    /// a folder moved below itself, is none.
    fn change(&mut self) {
        let tree = Tree::read(&self.mounted.path(""));
        let all = tree.paths();
        let pick = |folder: bool, at: usize| {
            let one: Vec<_> = (all.iter())
                .filter(|(_, inode)| tree.nodes[inode].folder == folder)
                .collect();
            (!one.is_empty()).then(|| one[at % one.len()].clone())
        };
        let (at, to, kind) = (self.below(1 << 20), self.below(1 << 20), self.below(130));
        self.made += 1;
        let (file, folder) = (pick(false, at), pick(true, at));
        if let (100.., Some((folder, _)), Some((other, _))) = (kind, &folder, pick(true, to)) {
            let _ = self.again(&tree, folder, &other);
            return;
        }
        let parent = pick(true, to).filter(|_| to % 4 > 0);
        let parent = parent.map_or(String::new(), |(path, _)| path);
        let place = |path: &str| self.mounted.path(path.trim_start_matches('/'));
        let new = place(&format!(
            "{parent}/{}{}",
            ["a", "b", "z"][to % 3],
            self.made
        ));
        let (Some((file, inode)), Some((folder, above))) = (file, folder) else {
            fs::create_dir(&new).unwrap();
            fs::write(new.join("file"), b"first").unwrap();
            return;
        };
        self.touched.extend([inode, above]);
        let (file, folder) = (place(&file), place(&folder));
        let mode = |bits: [u32; 3]| fs::Permissions::from_mode(bits[to % 3]);
        let _ = match kind {
            0..=14 => fs::write(&new, format!("made {}", self.made)),
            15..=29 => {
                fs::read(&file).and_then(|text| fs::write(&file, [&text[..], b"."].concat()))
            }
            30..=37 => fs::create_dir(&new),
            38..=41 => fs::set_permissions(&file, mode([0o600, 0o644, 0o640])),
            42..=47 => fs::set_permissions(&folder, mode([0o700, 0o755, 0o750])),
            48..=55 => fs::rename(&file, &new),
            56..=69 => fs::rename(&folder, &new),
            70..=74 => fs::rename(&folder, &new).and_then(|()| fs::rename(&new, &folder)),
            75..=78 => fs::write(&new, b"other").and_then(|()| fs::rename(&new, &file)),
            79..=86 => fs::hard_link(&file, &new),
            87..=95 => fs::remove_file(&file),
            _ => fs::remove_dir_all(&folder),
        };
    }
    /// A change that takes old names again: `folder` is made anew with some of
    /// its names, or `other` takes its place, or something has a path of the
    /// base that nothing has now.
    fn again(&mut self, tree: &Tree, folder: &str, other: &str) -> std::io::Result<()> {
        let (kind, at) = (self.below(9), self.below(1 << 20));
        let place = |path: &str| self.mounted.path(path.trim_start_matches('/'));
        let now: BTreeSet<String> = tree.paths().into_iter().map(|(path, _)| path).collect();
        match kind {
            0..=2 => {
                fs::remove_dir_all(place(folder))?;
                fs::create_dir(place(folder))?;
                let below = |path: &&String| path.starts_with(&format!("{folder}/"));
                for (index, path) in now.iter().filter(below).enumerate() {
                    // Not below a name that is a file this time.
                    let _ = match (at >> (index % 16)) & 3 {
                        0 => Ok(()),
                        1 => fs::create_dir_all(place(path)),
                        _ => fs::create_dir_all(place(path).parent().unwrap())
                            .and_then(|()| fs::write(place(path), b"again")),
                    };
                }
                Ok(())
            }
            3 => fs::remove_dir_all(place(folder))
                .and_then(|()| fs::rename(place(other), place(folder))),
            4 => {
                let between = place(&format!("/between{}", self.made));
                fs::rename(place(folder), &between)?;
                let swapped = fs::rename(place(other), place(folder));
                fs::rename(between, place(if swapped.is_ok() { other } else { folder }))
            }
            _ => {
                let base = self.base.paths().into_iter().map(|(path, _)| path);
                let old: Vec<_> = base.filter(|path| !now.contains(path)).collect();
                let Some(old) = old.get(at % old.len().max(1)) else {
                    return Ok(());
                };
                fs::create_dir_all(place(old).parent().unwrap())?;
                match at % 5 {
                    0 | 1 => fs::write(place(old), b"old name"),
                    2 => fs::create_dir(place(old)),
                    _ => fs::rename(place(other), place(old)),
                }
            }
        }
    }
    /// The list in one read and in pages is what the comparison gives.
    fn check(&mut self) {
        let now = Tree::read(&self.mounted.path(""));
        let (must, may) = compared(&self.base, &now, &self.touched);
        let limit = [2, 3, 7, 40, 1000][self.below(5)];
        let mut all = vec![self.mounted.paged(limit)];
        let (entries, partial, next) = self.mounted.answer(None, None);
        if must.len() + may.len() < 100 {
            assert!(next.is_none());
            all.push((entries, partial));
        }
        for (entries, lacks) in all {
            self.lists[usize::from(lacks)] += 1;
            let listed: Listed = entries.iter().cloned().collect();
            let paths: BTreeSet<_> = entries.iter().map(|(path, ..)| path).collect();
            assert_eq!(paths.len(), entries.len(), "listed twice: {entries:?}");
            let other = |(path, change, kind): &(String, String, String)| {
                let kind = if kind == "file" { "dir" } else { "file" };
                let other = (path.clone(), change.clone(), kind.to_owned());
                may.contains(&other) && listed.contains(&other)
            };
            let missing = must.difference(&listed).filter(|one| !other(one));
            let missing: Vec<_> = missing.collect();
            let known = must.union(&may).cloned().collect();
            let wrong: Vec<_> = listed.difference(&known).collect();
            assert!(
                (lacks || missing.is_empty()) && wrong.is_empty(),
                "after {} changes, {limit} a page: missing {missing:?}, wrong {wrong:?}",
                self.made
            );
        }
    }
}

#[test]
fn a_random_history_is_listed_as_the_trees_differ() {
    let mounted = Mounted::new("named-random", |source| {
        for folder in ["a/b/c", "a/d", "e/f"] {
            fs::create_dir_all(source.join(folder)).unwrap();
        }
        let files = [
            "one",
            "a/two",
            "a/b/three",
            "a/b/c/four",
            "a/d/five",
            "e/f/six",
        ];
        for file in files {
            fs::write(source.join(file), file).unwrap();
        }
        fs::hard_link(source.join("one"), source.join("a/b/c/first")).unwrap();
        7 + files.len()
    });
    let base = Tree::read(&mounted.path(""));
    let mut history = History {
        mounted,
        seed: 0x9e37_79b9_7f4a_7c15,
        made: 0,
        base,
        touched: BTreeSet::new(),
        lists: [0; 2],
    };
    for _ in 0..160 {
        for _ in 0..=history.below(5) {
            history.change();
        }
        if history.below(4) == 0 {
            history.mounted.forget();
        }
        history.check();
        match history.below(12) {
            // The changes of a Commit that runs, with some above them, and
            // then of one that failed.
            0 => {
                let operation = history.mounted.operation();
                let route = operation.workspace().route();
                let capture = operation.overlay().capture(route).unwrap();
                history.check();
                history.change();
                history.change();
                history.check();
                operation.overlay().resolve_failed(route, capture).unwrap();
                history.check();
            }
            1 | 2 => {
                history.mounted.commit();
                history.base = Tree::read(&history.mounted.path(""));
                history.touched.clear();
            }
            _ => {}
        }
    }
    println!("lists whole, lists that lack a change: {:?}", history.lists);
    assert!(history.lists[0] > 2 * history.lists[1]);
    history.mounted.end();
}
