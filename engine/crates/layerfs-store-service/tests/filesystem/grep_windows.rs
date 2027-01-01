//! `file.grep` on a SQLite Store looks at the files it gathers in the order
//! their packs hold them, a window of stored records at a time, and answers in
//! the order of the walk (layerfs-project#461). So whatever a window holds, the
//! pages are those of a search that reads one file after the other, which is the
//! reference here: with texts of more bytes than a window or a page keeps, with
//! a chunked file, with files that share a content, and with texts stored as
//! changes of texts the tree no longer has. And nothing it answers was not
//! checked: what is broken in the Store ends the page that needs it.
use crate::support;

use layerfs_content::ObjectId;
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::{
    pack::layout,
    read::{Place, Scan},
};
use layerfs_store_service::filesystem::root;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};
use support::{write, Fixture};

/// The files of a tree by their names, folder by folder: the order of a walk.
type Tree = BTreeMap<Vec<String>, Vec<u8>>;

const NEEDLE: &str = "needle";

fn put(tree: &mut Tree, path: &str, text: impl Into<Vec<u8>>) {
    let names = path.split('/').skip(1).map(str::to_owned).collect();
    assert!(tree.insert(names, text.into()).is_none(), "{path}");
}

/// `lines` lines of their own, every `every`th with the needle.
fn text(seed: &str, lines: usize, every: usize) -> String {
    let line = |n: usize| match n % every {
        0 => format!("{seed} {n} a Needle and a {NEEDLE} {n}\n"),
        _ => format!("{seed} {n} {:x}\n", n * 2_654_435_761),
    };
    (1..=lines).map(line).collect()
}

fn sample() -> Tree {
    let mut tree = Tree::new();
    for folder in 0..6 {
        for n in 0..60 {
            let end = if n % 2 == 0 { "ts" } else { "md" };
            let path = format!("/d{folder}/f{n:02}.{end}");
            match n {
                7 => put(&mut tree, &path, ""),
                // The same in every folder.
                10 | 11 => put(&mut tree, &path, text("same", 9, 4)),
                20 => put(&mut tree, &path, format!("{folder}\0{NEEDLE}\n")),
                _ if n % 3 == 0 => put(&mut tree, &path, text(&path, 30, 11)),
                _ => put(&mut tree, &path, text(&path, 30, 99)),
            }
        }
        // By names `f30` comes before `f30-x.ts`, by whole paths after it.
        put(
            &mut tree,
            &format!("/d{folder}/f30/in.ts"),
            text("in", 5, 2),
        );
        put(&mut tree, &format!("/d{folder}/f30-x.ts"), text("x", 5, 2));
    }
    // More than the 4 MiB of texts a page keeps, each near the largest that is
    // stored whole, so nine or so to a window.
    for n in 0..44 {
        let seed = format!("wide {n}");
        put(
            &mut tree,
            &format!("/wide/t{n:02}.ts"),
            text(&seed, 4_300, 1_000),
        );
    }
    // A chunked file, larger than a window.
    put(&mut tree, "/wide/u.ts", text("chunked", 60_000, 9_000));
    tree
}

fn path(names: &[String]) -> String {
    format!("/{}", names.join("/"))
}

fn installed(label: &str, tree: &Tree) -> Fixture {
    Fixture::new(label, |source| {
        let mut folders = BTreeSet::new();
        for (names, text) in tree {
            let file = source.join(names.join("/"));
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
            folders.extend((1..names.len()).map(|n| names[..n].to_vec()));
        }
        tree.len() + folders.len()
    })
}

type Fields = Vec<(&'static str, SdkValue)>;

/// What a page answers of a line, a file's count, or a file: its path, its line
/// number or count, and its text.
type Item = (String, i64, String);

fn items(reply: &SdkValue) -> Vec<Item> {
    let item = |item: &SdkValue| {
        let number = item.get_int("line").or(item.get_int("count"));
        let text = item.get_text("text").unwrap_or_default().to_owned();
        let path = item.get_text("path").unwrap().to_owned();
        (path, number.unwrap_or(0), text)
    };
    support::items(reply).iter().map(item).collect()
}

/// Every page of a search, each from where the one before ended, and the files
/// it skipped.
fn pages(fixture: &Fixture, branch: &str, fields: &Fields, limit: i64) -> (Vec<Item>, i64) {
    let (mut all, mut from) = (Vec::new(), Fields::new());
    loop {
        let mut call = fields.clone();
        call.push(("branch", SdkValue::text(branch)));
        call.push(("pageSize", SdkValue::Int(limit)));
        call.extend(from.clone());
        let reply = fixture.call("file.grep", call);
        let page = items(&reply);
        assert!(page.len() as i64 <= limit, "{} of {limit}", page.len());
        all.extend(page);
        if !reply.get_bool("hasMore") {
            return (all, reply.get_int("skipped").unwrap());
        }
        let next = reply.get("nextResume").unwrap();
        from.clear();
        for (name, after) in [
            ("path", "afterPath"),
            ("root", "afterRoot"),
            ("skipped", "afterSkipped"),
            ("offset", "afterOffset"),
            ("line", "afterLine"),
            ("following", "afterFollowing"),
            ("done", "afterDone"),
            ("proof", "afterProof"),
        ] {
            if let Some(value) = next.get(name) {
                from.push((after, value.clone()));
            }
        }
    }
}

/// What one file after the other gives: the lines `matched` takes, and the
/// files with a NUL.
fn reference(
    tree: &Tree,
    named: &dyn Fn(&str) -> bool,
    matched: &dyn Fn(&str) -> bool,
) -> (Vec<Item>, i64) {
    let (mut found, mut skipped) = (Vec::new(), 0);
    for (names, text) in tree.iter().filter(|(names, _)| named(&path(names))) {
        if text.contains(&0) {
            skipped += 1;
            continue;
        }
        let text = std::str::from_utf8(text).unwrap();
        for (n, line) in text.split_inclusive('\n').enumerate() {
            if matched(line) {
                found.push((path(names), n as i64 + 1, line.to_owned()));
            }
        }
    }
    (found, skipped)
}

fn pattern(pattern: &str) -> Fields {
    vec![("pattern", SdkValue::text(pattern))]
}

#[test]
fn pages_of_any_size_answer_in_the_order_of_the_walk() {
    let tree = sample();
    let fixture = installed("grep-windows-pages", &tree);
    let every = |_: &str| true;
    let yes = || SdkValue::Bool(true);
    let (lines, skipped) = reference(&tree, &every, &|line| line.contains(NEEDLE));
    let wide = lines
        .iter()
        .filter(|(path, ..)| path.starts_with("/wide/t"));
    assert_eq!((wide.count(), skipped), (44 * 4, 6));
    for limit in [7, 64, 1_000] {
        let found = pages(&fixture, "main", &pattern(NEEDLE), limit);
        assert!(found == (lines.clone(), skipped), "a page of {limit}");
    }
    let mut either = pattern("NEEDLE 2");
    either.push(("ignoreCase", yes()));
    let folded = |line: &str| line.to_lowercase().contains("needle 2");
    let found = pages(&fixture, "main", &either, 9);
    assert!(found == reference(&tree, &every, &folded), "either case");
    let mut expression = pattern("needle [0-9]*0$");
    expression.push(("extended", yes()));
    let ends = |line: &str| line.contains(NEEDLE) && line.ends_with("0\n");
    let found = pages(&fixture, "main", &expression, 9);
    assert!(found == reference(&tree, &every, &ends), "an expression");

    let mut counts: Vec<Item> = Vec::new();
    for (path, ..) in &lines {
        match counts.last_mut().filter(|(last, ..)| last == path) {
            Some((_, count, _)) => *count += 1,
            None => counts.push((path.clone(), 1, String::new())),
        }
    }
    for limit in [5, 150, 1_000] {
        let mut count = pattern(NEEDLE);
        count.push(("count", yes()));
        let found = pages(&fixture, "main", &count, limit);
        assert!(found == (counts.clone(), skipped), "counts, {limit}");
        let mut files = pattern(NEEDLE);
        files.push(("filesOnly", yes()));
        let mut named = counts.clone();
        named.iter_mut().for_each(|(_, count, _)| *count = 0);
        let found = pages(&fixture, "main", &files, limit);
        assert!(found == (named, skipped), "files, {limit}");
    }
    fixture.cleanup();
}

#[test]
fn a_file_left_out_by_its_name_is_not_looked_for() {
    let tree = sample();
    let fixture = installed("grep-windows-include", &tree);
    let include = |glob: &str| {
        let mut fields = pattern(NEEDLE);
        fields.push(("include", SdkValue::text(glob)));
        fields
    };
    for limit in [7, 1_000] {
        let named = |path: &str| path.ends_with(".md");
        let lines = reference(&tree, &named, &|line| line.contains(NEEDLE));
        let found = pages(&fixture, "main", &include("*.md"), limit);
        assert!(found == lines, "a page of {limit}");
    }
    let ids = |glob: &str| {
        let before = fixture.work();
        pages(&fixture, "main", &include(glob), 1_000);
        fixture.since(before).object_ids
    };
    // The first call leaves what both read of the folders.
    let none = (ids("*.none"), ids("*.none")).1;
    let (few, files) = (ids("f0?.md"), 6 * 5);
    println!("GREP_WINDOWS_INCLUDE none={none} few={few} files={files}");
    assert!((1..=files).contains(&(few - none)), "{none} {few}");
    fixture.cleanup();
}

/// The contents of `paths` on `branch`, and where they are stored.
fn places(fixture: &Fixture, branch: &str, paths: &[String]) -> Vec<(ObjectId, Place)> {
    let store = &fixture.service.store;
    let stack = layerfs_store_service::lookup::project(store, "installed").unwrap();
    let (reader, snap) = root::open(store, &stack, branch).unwrap();
    let id = |path: &String| {
        let entry = root::lookup(reader.as_ref(), &snap.tree, path).unwrap();
        entry.unwrap().value.content_root
    };
    let ids: Vec<ObjectId> = paths.iter().map(id).collect();
    let places = reader.places(&ids).unwrap().unwrap();
    let place = |(id, place): (ObjectId, Option<Place>)| (id, place.unwrap());
    ids.into_iter().zip(places).map(place).collect()
}

/// What a window hands on of `files`, each alone, and the objects it rebuilt.
fn window(fixture: &Fixture, files: &[(ObjectId, Place)]) -> (Vec<Result<Vec<u8>, String>>, u64) {
    let store = &fixture.service.store;
    let stack = layerfs_store_service::lookup::project(store, "installed").unwrap();
    let (reader, _) = root::open(store, &stack, "main").unwrap();
    let ids: Vec<ObjectId> = files.iter().map(|(id, _)| *id).collect();
    let places: Vec<Option<Place>> = files.iter().map(|(_, place)| Some(*place)).collect();
    let (mut scan, mut found) = (Scan::new().unwrap(), Vec::new());
    while found.len() < ids.len() {
        let from = found.len();
        let mut take = |_: usize, bytes: layerfs_storage::StorageResult<&[u8]>| {
            found.push(bytes.map(<[u8]>::to_vec).map_err(|error| error.to_string()));
        };
        let took = reader.window(&mut scan, &ids[from..], &places[from..], &mut take);
        assert!(took.unwrap() > 0);
    }
    (found, scan.work.rebuilt)
}

#[test]
fn a_text_stored_as_a_change_of_one_outside_the_tree_is_found() {
    let mut tree = Tree::new();
    for n in 0..200 {
        let seed = format!("file {n}");
        put(&mut tree, &format!("/f{n:03}"), text(&seed, 120, 50));
    }
    let fixture = installed("grep-windows-bases", &tree);
    fixture.fork("edited");
    // Each text changes in one line, so it is stored as that change.
    let mut changes = Vec::new();
    for (n, (names, text)) in tree.iter_mut().enumerate() {
        let new = format!("file {n} 60 now a {NEEDLE} too\n");
        let old = format!("file {n} 60 {:x}\n", 60usize * 2_654_435_761);
        let changed = std::str::from_utf8(text).unwrap().replace(&old, &new);
        assert!(changed.contains(&new) && !changed.contains(&old));
        *text = changed.into_bytes();
        changes.push(write(&path(names), text.clone()));
    }
    fixture.apply("edited", changes);
    let paths: Vec<String> = tree.keys().map(|names| path(names)).collect();
    let (texts, rebuilt) = window(&fixture, &places(&fixture, "edited", &paths));
    let texts: Vec<Vec<u8>> = texts.into_iter().map(Result::unwrap).collect();
    assert!(texts.iter().eq(tree.values()));
    println!("GREP_WINDOWS_BASES files={} rebuilt={rebuilt}", tree.len());
    assert!(rebuilt >= 300, "{rebuilt}: most stand on a text of `main`");

    for limit in [7, 1_000] {
        let lines = reference(&tree, &|_| true, &|line| line.contains(NEEDLE));
        let found = pages(&fixture, "edited", &pattern(NEEDLE), limit);
        assert!(found == lines, "a page of {limit}");
    }
    fixture.cleanup();
}

/// Changes the Store of `fixture` on the disk, with nobody reading it.
fn on_disk(fixture: Fixture, change: impl FnOnce(&rusqlite::Connection)) -> Fixture {
    let host = fixture.close();
    fs::remove_file(host.directory.join("overlay.sqlite")).unwrap();
    let store = rusqlite::Connection::open(&host.config.path).unwrap();
    change(&store);
    drop(store);
    Fixture::open(host)
}

/// A change of the packs, which the Store itself never makes: its guards are off
/// for it. The digest of a pack stays that of the bytes before.
fn unguarded(store: &rusqlite::Connection, change: impl FnOnce()) {
    let guards = "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'pack'";
    let guards: Vec<(String, String)> = (store.prepare(guards).unwrap())
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (name, _) in &guards {
        store
            .execute_batch(&format!("DROP TRIGGER {name}"))
            .unwrap();
    }
    change();
    for (_, guard) in &guards {
        store.execute_batch(guard).unwrap();
    }
}

/// Changes one byte of a pack.
fn flip(store: &rusqlite::Connection, pack: i64, at: impl FnOnce(&[u8]) -> usize) {
    let body = "SELECT body FROM pack WHERE pack_id = ?1";
    let mut body: Vec<u8> = store.query_row(body, [pack], |row| row.get(0)).unwrap();
    let at = at(&body);
    body[at] ^= 0x55;
    let set = "UPDATE pack SET body = ?2 WHERE pack_id = ?1";
    unguarded(store, || {
        let changed = store.execute(set, rusqlite::params![pack, body]);
        assert_eq!(changed.unwrap(), 1);
    });
}

/// The last byte but `back` of the record at `place`.
fn in_record(body: &[u8], place: Place, back: usize) -> usize {
    let header = layout::parse_header(body).unwrap();
    let group = layout::group_view(body, header, usize::from(place.group)).unwrap();
    let word = |at: usize| u32::from_le_bytes(*body[at..].first_chunk().unwrap()) as usize;
    let count = word(group.start);
    let ends = group.start + 4;
    ends + 4 * count + word(ends + 4 * usize::from(place.record)) - 1 - back
}

/// 200 files in one folder. Each has the needle once, and bytes that do not
/// compress, so its record holds them as they are.
fn noise() -> Tree {
    let mut tree = Tree::new();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    for n in 0..200 {
        let mut text = format!("{NEEDLE} {n}\n").into_bytes();
        for _ in 0..1_500 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            text.push(b'!' + (state % 90) as u8);
        }
        put(&mut tree, &format!("/f{n:03}"), text);
    }
    tree
}

/// The refusal of one page of `limit` lines, or how many it answers.
fn page(fixture: &Fixture, limit: i64) -> Result<usize, String> {
    let mut fields = pattern(NEEDLE);
    fields.push(("branch", SdkValue::text("main")));
    fields.push(("pageSize", SdkValue::Int(limit)));
    let reply = fixture.try_call("file.grep", fields);
    let reply = reply.map_err(|refusal| format!("{} {}", refusal.code, refusal.message))?;
    Ok(items(&reply).len())
}

/// [`page`], the objects it asked the Store for, and the statements.
fn page_asks(fixture: &Fixture, limit: i64) -> (Result<usize, String>, u64, u64) {
    let before = fixture.work();
    let found = page(fixture, limit);
    let asked = fixture.since(before);
    (found, asked.object_ids, asked.statements)
}

/// It ends it with the failure met, and nothing is asked for a second time.
#[test]
fn what_is_broken_ends_the_page_that_needs_it() {
    let paths = |range: std::ops::Range<usize>| -> Vec<String> {
        range.map(|n| format!("/f{n:03}")).collect()
    };
    type Change = fn(&rusqlite::Connection, ObjectId, Place);
    let record: Change =
        |store, _, place| flip(store, place.pack, |body| in_record(body, place, 40));
    let header: Change = |store, _, place| flip(store, place.pack, |_| 2);
    let missing: Change = |store, id, _| {
        let delete = "DELETE FROM object_location WHERE object_id = ?1";
        let id = id.as_bytes().to_vec();
        store.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        assert_eq!(store.execute(delete, [id]).unwrap(), 1);
    };
    // A page of 10 lines ends in the group of the first 64 files.
    let pack: Change = |store, _, place| {
        store.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let delete = "DELETE FROM pack WHERE pack_id = ?1";
        unguarded(store, || {
            assert_eq!(store.execute(delete, [place.pack]).unwrap(), 1);
        });
    };
    for (what, change, broken, ten, all) in [
        ("a record the page needs", record, 3, false, false),
        ("a record of the same group", record, 50, false, false),
        ("a record of a later group", record, 150, true, false),
        ("a missing record the page needs", missing, 3, false, false),
        (
            "a missing record of the same group",
            missing,
            50,
            false,
            false,
        ),
        (
            "a missing record of a later group",
            missing,
            150,
            true,
            false,
        ),
        ("the header of the page's pack", header, 3, false, false),
        ("no pack for the page", pack, 3, false, false),
    ] {
        let fixture = installed("grep-windows-broken", &noise());
        let (sound, objects, statements) = page_asks(&fixture, 10);
        assert_eq!((sound, page(&fixture, 1_000)), (Ok(10), Ok(200)));
        let (id, place) = places(&fixture, "main", &paths(broken..broken + 1))[0];
        let fixture = on_disk(fixture, |store| change(store, id, place));
        let (first, asked, ran) = page_asks(&fixture, 10);
        let found = (first, page(&fixture, 1_000));
        println!("GREP_WINDOWS_BROKEN {what}: {asked} objects, {ran} statements, sound {objects}, {statements}, {found:?}");
        // One more asks whether the row of a pack that does not open is there.
        assert!(
            asked <= objects && ran <= statements + 1,
            "{what}: {asked} and {ran}"
        );
        assert_eq!((found.0.is_ok(), found.1.is_ok()), (ten, all), "{what}");
        // What is not there is named, whichever reader misses it.
        let gone = what.contains("missing record") || what.starts_with("no pack");
        for refused in [found.0, found.1].into_iter().filter_map(Result::err) {
            assert_eq!(refused.contains("ObjectMissing"), gone, "{what}: {refused}");
        }
        fixture.cleanup();
    }
}

/// The page ends in the second group of 64 files. To find its lines the window
/// looks at later ones too, and what is broken there is not the page's affair.
#[test]
fn what_is_broken_behind_the_page_does_not_end_it() {
    let mut tree = Tree::new();
    for n in 0..300 {
        let (every, lines) = if (70..90).contains(&n) {
            (1, 12)
        } else {
            (99, 12)
        };
        let text = match n {
            200 => text("chunked", 30_000, 31_000),
            _ => text(&format!("file {n}"), lines, every),
        };
        put(&mut tree, &format!("/f{n:03}"), text);
    }
    for (what, broken, change) in [
        (
            "a chunked file",
            200,
            "UPDATE object_location SET record_number = record_number + 1",
        ),
        (
            "a small file",
            210,
            "UPDATE object_location SET record_number = record_number + 1",
        ),
        ("no chunked file", 200, "DELETE FROM object_location"),
        ("no small file", 210, "DELETE FROM object_location"),
    ] {
        let fixture = installed("grep-windows-behind", &tree);
        let (id, _) = places(&fixture, "main", &[format!("/f{broken}")])[0];
        let fixture = on_disk(fixture, |store| {
            store.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            let change = format!("{change} WHERE object_id = ?1");
            assert_eq!(store.execute(&change, [id.as_bytes().to_vec()]).unwrap(), 1);
        });
        let found = (page(&fixture, 100), page(&fixture, 1_000));
        println!("GREP_WINDOWS_BEHIND {what}: {found:?}");
        assert!(found.0 == Ok(100) && found.1.is_err(), "{what}");
        fixture.cleanup();
    }
}

#[test]
fn a_text_asked_for_twice_is_checked_each_time() {
    let fixture = installed("grep-windows-twice", &noise());
    let file = places(&fixture, "main", &["/f003".to_owned()])[0];
    let fixture = on_disk(fixture, |store| {
        flip(store, file.1.pack, |body| in_record(body, file.1, 40));
    });
    let (found, _) = window(&fixture, &[file, file, file]);
    let bad: Vec<bool> = found.iter().map(Result::is_err).collect();
    assert_eq!(
        bad, [true; 3],
        "bytes that are not the content's were handed on"
    );
    fixture.cleanup();
}
