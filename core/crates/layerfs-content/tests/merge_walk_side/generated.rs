//! Generated merges of trees whose entries both sides move, exchange, replace,
//! delete and make again. No merge may refuse, and what one side did to a file
//! is in the result, at a place that stands for its own, or a conflict or a
//! rule's decision at that place says so, whatever is reported elsewhere.

use super::places::{line, merges};
use super::*;

#[test]
fn fresh_serials_cover_partial_and_full_key_windows() {
    for count in [63, 64, 65, 128, 129] {
        let pool = Pool::default();
        let base = Model::new();
        let mut ours = base.fork(10_000, 2_000_000);
        let mut theirs = base.fork(20_000, 3_000_000);
        ours.write("/ours", "ours");
        for i in 0..count {
            theirs.write(&format!("/added-{i:03}"), &format!("{i}"));
        }
        let roots = roots(&pool, &base, &ours, &theirs);
        theirs.clock = 2_000_000;
        theirs.write("/ours", "ours");
        let expected = dump(&pool, tree(&pool, &theirs, None));
        for walk in [WalkSide::Ours, WalkSide::Theirs] {
            let merged = merge(&pool, roots, walk, RulesFrom::Ours).unwrap();
            assert_eq!(
                dump(&pool, merged.outcome.root),
                expected,
                "{count} {walk:?}"
            );
            assert!(merged.outcome.conflicts.is_empty());
        }
    }
}

/// Generates a tree and what is done to it.
struct Generator {
    random: Random,
    /// The last text written, each being new, or none when texts repeat.
    texts: Option<u32>,
    /// Whether there are hard links and symlinks.
    links: bool,
    names: &'static [&'static str],
}

/// Paths of folders, the root first, and of files and symlinks, but for the
/// rules.
fn paths(model: &Model) -> (Vec<String>, Vec<String>) {
    let all = model.paths().into_iter();
    let (folders, files): (Vec<_>, Vec<_>) =
        all.partition(|(_, serial)| model.dirs.contains_key(serial));
    let paths = |entries: Vec<(String, u64)>| -> Vec<String> {
        let paths = entries.into_iter().map(|(path, _)| path);
        paths.filter(|path| path != "/.lww").collect()
    };
    (paths(folders), paths(files))
}

fn is_symlink(model: &Model, path: &str) -> bool {
    let entry = model.at(path).map(|serial| &model.nodes[&serial].body);
    matches!(entry, Some(Body::Link(_)))
}

impl Generator {
    fn text(&mut self) -> String {
        let text = match &mut self.texts {
            Some(last) => {
                *last += 1;
                *last
            }
            None => self.random.below(4) as u32,
        };
        format!("{text}\n")
    }

    fn write(&mut self, model: &mut Model, path: &str) {
        if is_symlink(model, path) {
            model.rm(path);
        }
        let text = self.text();
        model.write(path, &text);
    }

    /// A name in some folder.
    fn name(&mut self, folders: &[String]) -> String {
        let folder = self.random.pick(folders).expect("root");
        join(folder, self.names[self.random.below(self.names.len())])
    }

    fn tree(&mut self, entries: usize) -> Model {
        let mut model = Model::new();
        for _ in 0..entries {
            let (folders, files) = paths(&model);
            let path = self.name(&folders);
            if model.at(&path).is_some() {
                continue;
            }
            match (self.random.below(7), self.random.pick(&files)) {
                (5, _) if self.links => {
                    model.symlink(&path, "t");
                }
                (6, Some(file)) if self.links => {
                    model.link(file, &path);
                }
                (0..=2, _) => {
                    model.mkdir(&path);
                }
                _ => self.write(&mut model, &path),
            }
        }
        model
    }

    /// One step, or nothing when it does not apply.
    fn step(&mut self, model: &mut Model) {
        let (folders, files) = paths(model);
        let mut folder = || self.random.pick(&folders[1..]).cloned();
        let [folder, onto] = [folder(), folder()];
        let mut file = || self.random.pick(&files).cloned();
        let [file, over] = [file(), file()];
        let fresh = self.name(&folders);
        let absent = model.at(&fresh).is_none();
        let apart = |one: &str, two: &str| !within(one, two) && !within(two, one);
        match (self.random.below(24), folder, file) {
            (0 | 1, Some(folder), _) if absent && !within(&fresh, &folder) => {
                model.mv(&folder, &fresh);
            }
            // Onto another one, as after its deletion.
            (2, Some(folder), _) => {
                if let Some(onto) = onto.filter(|onto| apart(onto, &folder)) {
                    model.mv(&folder, &onto);
                }
            }
            (3 | 4, _, Some(file)) => {
                if let Some(over) = over.filter(|over| *over != file) {
                    model.mv(&file, &over);
                }
            }
            // Made again, with some of its files.
            (5 | 6, Some(folder), _) => {
                model.rm(&folder).mkdir(&folder);
                for file in files.iter().filter(|file| split(file).0 == folder) {
                    if self.random.below(2) == 0 {
                        self.write(model, file);
                    }
                }
            }
            (7, Some(folder), _) => {
                model.rm(&folder);
            }
            (8, Some(folder), _) => {
                model.rm(&folder);
                self.write(model, &folder);
            }
            (9, _, Some(file)) => {
                model.rm(&file).mkdir(&file);
            }
            (10, _, Some(file)) if absent => {
                model.mv(&file, &fresh);
            }
            (11, _, Some(file)) => {
                model.rm(&file);
            }
            (12 | 13, _, Some(file)) => self.write(model, &file),
            (14, _, Some(file)) => {
                model.rm(&file);
                self.write(model, &file);
            }
            (15, ..) if absent => self.write(model, &fresh),
            (16, ..) if absent => {
                model.mkdir(&fresh);
            }
            (17, _, Some(file)) if !is_symlink(model, &file) => {
                model.chmod(&file, 0o600);
            }
            (18, _, Some(file)) if absent && self.links => {
                model.link(&file, &fresh);
            }
            (19, ..) if absent && self.links => {
                model.symlink(&fresh, "t");
            }
            // Made again, with some of its entries put back.
            (20 | 21, Some(folder), _) => {
                model.mv(&folder, "/aside").mkdir(&folder);
                let old: Vec<String> = model.dirs[&model.get("/aside")].keys().cloned().collect();
                for name in old {
                    if self.random.below(2) == 0 {
                        model.mv(&join("/aside", &name), &join(&folder, &name));
                    }
                }
                if absent && !within(&fresh, &folder) && self.random.below(2) == 0 {
                    model.mv("/aside", &fresh);
                } else {
                    model.rm("/aside");
                }
            }
            // Two entries change places.
            (_, Some(folder), _) => {
                let with = onto.into_iter().chain(over).nth(self.random.below(2));
                if let Some(with) = with.filter(|with| apart(with, &folder)) {
                    model.mv(&folder, "/aside").mv(&with, &folder);
                    model.mv("/aside", &with);
                }
            }
            _ => {}
        }
    }
}

/// A tree by path, with the serials, which tell a moved entry from a new one,
/// the modes and the times.
fn listed(model: &Model) -> String {
    let entries = model.paths().into_iter().map(|(path, serial)| {
        let node = &model.nodes[&serial];
        let text = match &node.body {
            Body::File(text) | Body::Wider(text) | Body::Link(text) => {
                format!("={:?}", String::from_utf8_lossy(text))
            }
            Body::Dir => String::new(),
        };
        format!("  {path}{text} #{serial} {:o} {}", node.mode, node.mtime)
    });
    entries.collect::<Vec<_>>().join("\n")
}

/// A name of an entry: the folder it is in, the name there, and its path.
type Place = (u64, String, String);

/// A tree by serial.
struct Tree<'a> {
    model: &'a Model,
    places: BTreeMap<u64, Vec<Place>>,
}

impl<'a> Tree<'a> {
    fn of(model: &'a Model) -> Self {
        let mut places: BTreeMap<u64, Vec<Place>> = BTreeMap::new();
        for (path, serial) in model.paths().into_iter().skip(1) {
            let (folder, name) = split(&path);
            let place = (model.get(folder), name.to_owned(), path.clone());
            places.entry(serial).or_default().push(place);
        }
        Self { model, places }
    }

    fn names(&self, serial: u64) -> &[Place] {
        self.places.get(&serial).map_or(&[], Vec::as_slice)
    }

    fn path(&self, serial: u64) -> Option<&str> {
        match serial {
            ROOT => Some("/"),
            _ => self.names(serial).first().map(|(_, _, path)| path.as_str()),
        }
    }

    /// The file or symlink this tree has by that serial.
    fn file(&self, serial: u64) -> Option<(String, u32)> {
        let node = self.model.nodes.get(&serial)?;
        self.names(serial).first()?;
        match &node.body {
            Body::File(text) | Body::Wider(text) | Body::Link(text) => {
                let text = String::from_utf8_lossy(text);
                Some((text.trim_end().to_owned(), node.mode))
            }
            Body::Dir => None,
        }
    }

    /// The names in this tree of a folder of `side`: of the folder itself, or
    /// of the one at its name, when `side` made it again.
    fn folder(&self, side: &Tree<'_>, folder: u64) -> Option<&BTreeMap<String, u64>> {
        if self.path(folder).is_some() {
            return self.model.dirs.get(&folder);
        }
        let (above, name, _) = side.names(folder).first()?;
        self.model.dirs.get(self.folder(side, *above)?.get(name)?)
    }

    /// What this tree has at a place of `side`: in that folder, or at its path.
    fn at(&self, side: &Tree<'_>, (folder, name, path): &Place) -> Option<u64> {
        match self.folder(side, *folder) {
            Some(names) => names.get(name).copied(),
            None => self.model.at(path),
        }
    }
}

/// What a merge gave: each entry by path, with its serial and, for a file or a
/// symlink, its text and mode; and the paths it reports.
struct Merged {
    held: BTreeMap<String, (u64, Option<(String, u32)>)>,
    reported: Vec<String>,
}

impl Merged {
    fn of(pool: &Pool, outcome: &MergeOutcome) -> Self {
        let mut read = FilesystemRead::new(pool, outcome.root).expect("reader");
        let serials: BTreeMap<String, u64> = entries(&mut read).into_iter().collect();
        let shown = dump(pool, outcome.root);
        let held = shown.iter().map(|entry| {
            let parts: Vec<&str> = entry.splitn(6, ' ').collect();
            let [path, kind, mode, _time, _form, body] = parts[..] else {
                panic!("{entry}");
            };
            let mode = u32::from_str_radix(mode, 8).expect("mode");
            let text = body.split('"').nth(1).filter(|_| kind != "Directory");
            let file = text.map(|text| (text.replace("\\n", "\n"), mode));
            (path.to_owned(), (serials[path], file))
        });
        let conflicts = outcome.conflicts.iter().map(|conflict| &conflict.path);
        let ruled = outcome.lww.iter().map(|ruled| &ruled.path);
        Self {
            held: held.collect(),
            reported: conflicts.chain(ruled).cloned().collect(),
        }
    }

    /// Where a folder of `side` is: itself, or the one it became at its name.
    fn folder(&self, side: &Tree<'_>, folder: u64) -> Option<String> {
        let mut held = self.held.iter();
        if let Some((path, _)) = held.find(|(_, (serial, _))| *serial == folder) {
            return Some(path.clone());
        }
        let (above, name, _) = side.names(folder).first()?;
        let path = join(&self.folder(side, *above)?, name);
        let (_, file) = self.held.get(&path)?;
        file.is_none().then_some(path)
    }
}

/// The folders above a place of `side`, each with the path of the place below it.
fn above(place: &Place, side: &Tree<'_>) -> Vec<(u64, String)> {
    let mut folders = vec![(place.0, place.1.clone())];
    loop {
        let (folder, below) = folders.last().expect("folder");
        let Some((parent, name, _)) = side.names(*folder).first() else {
            return folders;
        };
        folders.push((*parent, format!("{name}/{below}")));
    }
}

/// The paths of a place of `side` in each tree and in the result, by every
/// folder above it.
fn paths_of(place: &Place, side: &Tree<'_>, trees: [&Tree<'_>; 3], result: &Merged) -> Vec<String> {
    let mut paths = vec![place.2.clone()];
    for (folder, below) in above(place, side) {
        let here = trees.map(|tree| tree.path(folder).map(str::to_owned));
        let folders = here.into_iter().chain([result.folder(side, folder)]);
        paths.extend(folders.flatten().map(|folder| join(&folder, &below)));
    }
    paths
}

/// True when `side` only added its new file at `place` to a folder that `other`
/// replaced by a file: by what the folders are, or by their paths.
fn added_below_a_file(place: &Place, base: &Tree<'_>, [side, other]: [&Tree<'_>; 2]) -> bool {
    let is_file = |at: Option<u64>| at.is_some_and(|at| other.file(at).is_some());
    let had = |at: Option<u64>| at.and_then(|at| base.file(at)).is_some();
    if !had(base.model.at(&place.2)) {
        let mut path = split(&place.2).0;
        while path != "/" {
            let was = base.model.at(path);
            if was.is_some() && !had(was) && is_file(other.model.at(path)) {
                return true;
            }
            path = split(path).0;
        }
    }
    if had(base.at(side, place)) {
        return false;
    }
    let mut folder = place.0;
    while let Some(above) = side.names(folder).first() {
        let old = base.names(folder).first();
        if is_file(other.at(side, above)) || old.is_some_and(|old| is_file(other.at(base, old))) {
            return true;
        }
        folder = above.0;
    }
    false
}

/// The files of `side` that `result`, its merge with `other`, neither holds nor
/// reports: those it wrote, put at another name or gave a mode, and those that
/// neither side touched. Left out are files only added to a folder that `other`
/// replaced by a file, which go with it, and files of several names whose names
/// a side changed.
fn lost(base: &Tree<'_>, [side, other]: [&Tree<'_>; 2], result: &Merged) -> Vec<String> {
    let trees = [base, side, other];
    let mut lost = Vec::new();
    for (&serial, names) in &side.places {
        let Some((text, mode)) = side.file(serial) else {
            continue;
        };
        let place = &names[0];
        let bound = trees.map(|tree| -> Vec<(u64, &str)> {
            let names = tree.names(serial).iter();
            names
                .map(|(folder, name, _)| (*folder, name.as_str()))
                .collect()
        });
        let moved = bound[0] != bound[1] || bound[0] != bound[2];
        if place.2 == "/.lww" || moved && bound.iter().any(|names| names.len() > 1) {
            continue;
        }
        let (was, there) = (base.file(serial), other.file(serial));
        let edited = was.as_ref().is_none_or(|(was, _)| *was != text);
        // The same bytes as the base has at the name are no change of it.
        let same = |tree: &Tree<'_>| {
            let (Some((text, _)), Some(place)) = (tree.file(serial), tree.names(serial).first())
            else {
                return false;
            };
            let folders = above(place, tree).into_iter();
            let named =
                folders.filter_map(|(folder, below)| Some(join(base.path(folder)?, &below)));
            named.chain([place.2.clone()]).any(|path| {
                let named = base.model.at(&path).and_then(|at| base.file(at));
                named.is_some_and(|(named, _)| named == text)
            })
        };
        if (edited || moved) && (same(side) || same(other)) {
            continue;
        }
        if was.is_none() && added_below_a_file(place, base, [side, other]) {
            continue;
        }

        // Another file with the same bytes at this name in `other` stands for
        // both: what is reported of it is reported of this one.
        let twin = other.at(side, place).filter(|at| {
            let there = other.file(*at);
            *at != serial && there.is_some_and(|(there, _)| there == *text)
        });
        let each = trees.into_iter().flat_map(|tree| {
            let names = tree.names(serial).iter();
            let names = names.chain(twin.map_or(&[][..], |twin| tree.names(twin)));
            names.flat_map(move |place| paths_of(place, tree, trees, result))
        });
        let own = result.held.iter().filter(|(_, (held, _))| *held == serial);
        let places: Vec<String> = each.chain(own.map(|(path, _)| path.clone())).collect();
        // One it did not edit is there as the other side has it.
        let texts = [
            Some(&text),
            there.as_ref().map(|(there, _)| there).filter(|_| !edited),
        ];
        let held = places.iter().filter_map(|path| result.held.get(path));
        let kept = held.clone().any(|(_, file)| {
            let mut lines = file.iter().flat_map(|(held, _)| held.lines());
            lines.any(|line| texts.iter().flatten().any(|text| *text == line))
        });
        // A mode it alone gave the file.
        let gave = match (&was, &there) {
            (Some((_, was)), Some((_, there))) => mode != *was && there == was,
            _ => false,
        };
        let other_mode = |(held, file): &(u64, Option<(String, u32)>)| {
            *held == serial && file.as_ref().is_some_and(|(_, held)| *held != mode)
        };
        let near = |at: &String| places.iter().any(|path| within(path, at));
        if (!kept || gave && held.into_iter().any(other_mode)) && !result.reported.iter().any(near)
        {
            lost.push(format!("{}={text}, mode {mode:o}", place.2));
        }
    }
    lost
}

/// The files and symlinks of a merge that reports nothing, or that it does
/// report: the same whichever side is ours and in the lane, but for a mode or a
/// link both sides gave.
fn files_of(shown: &str) -> Vec<String> {
    if shown.contains(['!', '~']) {
        return vec!["reported".to_owned()];
    }
    let files = shown.split(' ').filter_map(|entry| {
        let (path, text) = entry.split_once('=')?;
        let path = path.split('(').next().unwrap_or(path);
        Some(format!("{path}={}", text.trim_end_matches('&')))
    });
    files.collect()
}

/// `MERGE_MOVES_SEED` and `MERGE_MOVES_SEEDS` run other cases, or more of them;
/// of a single one the trees are printed.
#[test]
fn generated_moves_lose_nothing_without_a_report() {
    let mut merged = [0; 2];
    let knob = |name: &str, or: u64| {
        let set = std::env::var(name).ok().and_then(|set| set.parse().ok());
        set.unwrap_or(or)
    };
    let (first, seeds) = (
        knob("MERGE_MOVES_SEED", 0),
        knob("MERGE_MOVES_SEEDS", 1_200),
    );
    for seed in first..first + seeds {
        let mut random = Random(seed);
        let sizes = [
            [4, 8, 16, 40][random.below(4)],
            [2, 4, 8, 16][random.below(4)],
        ];
        let mut made = Generator {
            texts: (random.below(2) == 0).then_some(0),
            links: random.below(3) == 0,
            names: &NAMES[..[3, 4, 8][random.below(3)]],
            random,
        };
        let mut base = made.tree(sizes[0]);
        let ruled = seed % 3 == 2;
        // A rule applies to a path of one side, and which of its names a file
        // of several keeps is told by one of them.
        let one_result = !ruled && !made.links;
        if ruled {
            let rules = ["a", "/b", "*", "/a/**", "/c\nb"];
            base.write("/.lww", rules[made.random.below(rules.len())]);
        }
        // One in four starts from a tree newer than the base.
        let mut common = base.fork(5_000, 1_500_000);
        if seed % 4 == 3 {
            for _ in 0..4 {
                made.step(&mut common);
            }
        }
        let mut sides = [
            common.fork(10_000, 2_000_000),
            common.fork(20_000, 3_000_000),
        ];
        for side in &mut sides {
            for _ in 0..1 + made.random.below(sizes[1]) {
                made.step(side);
            }
        }
        let [ours, theirs] = &sides;
        let mut one_way = None;
        for (way, left, right) in [("", ours, theirs), (" exchanged", theirs, ours)] {
            let name = format!("generated moves {seed}{way}");
            let trees = || {
                let [base, left, right] = [&base, left, right].map(listed);
                format!("base:\n{base}\nours:\n{left}\ntheirs:\n{right}")
            };
            if seeds == 1 {
                eprintln!("{name}\n{}", trees());
            }
            let (pool, outcomes) = merges(&name, [&base, left, right]);
            for (how, outcome) in ["", " in the lane"].iter().zip(&outcomes) {
                let shown = line(&pool, outcome);
                let first: &mut String = one_way.get_or_insert(shown.clone());
                // Among repeated texts, a file moved onto another one can have
                // the bytes the base has there: one way it is no change of the
                // name, the other it conflicts with the deletion of the file.
                let chance = made.texts.is_none() && first.contains('!') != shown.contains('!');
                if one_result && !chance && files_of(first) != files_of(&shown) {
                    panic!("{name}{how}: {shown}\none way: {first}\n{}", trees());
                }
                let result = Merged::of(&pool, outcome);
                let [base, left, right] = [&base, left, right].map(Tree::of);
                for sides in [[&left, &right], [&right, &left]] {
                    let lost = lost(&base, sides, &result);
                    assert!(
                        lost.is_empty(),
                        "{name}{how} lost {lost:?}: {shown}\n{}",
                        trees()
                    );
                }
            }
            merged[usize::from(!outcomes[0].conflicts.is_empty())] += 1;
        }
    }
    eprintln!("merged {}, with conflicts {}", merged[0], merged[1]);
}
