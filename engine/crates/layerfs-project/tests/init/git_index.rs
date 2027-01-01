//! A git index of the source is imported as a mount shows its files.
//!
//! The indexes here are written by hand as git writes them, with the numbers
//! of another machine ([`ELSEWHERE`]); the object names are git's own
//! (`git hash-object`).
#![cfg(unix)]
use crate::support::{
    self, memory_acquisition::MemoryAcquisition, memory_history::MemoryHistory,
    memory_metadata::MemoryMetadata,
};
use layerfs_content::filesystem::inode_number;
use layerfs_content::filesystem::root::FilesystemRootId;
use layerfs_content::filesystem::tree::attribute::read::{read_portable, AttributeReadWork};
use layerfs_content::{read_all, FilesystemRead, LogicalPath};
use layerfs_project::{evidence, evidence_time, Initialized};
use layerfs_storage::Storage;
use layerfs_telemetry::timer::Timing;
use std::{
    fs::{self, File},
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use support::Fixture;

/// Stat data no mount shows: what an entry records before the import.
const ELSEWHERE: u32 = 77;
const FILE: u32 = 0o100_644;
const PROGRAM: u32 = 0o100_755;
const LINK: u32 = 0o120_000;
const REPOSITORY: u32 = 0o160_000;
/// Times of the fixtures: the files' and, later, the indexes'.
const WRITTEN: u64 = 1_700_000_000;
const INDEXED: u64 = WRITTEN + 60;

/// git's names of "hello\n", of `x` repeated and of the link target "same".
const HELLO: &str = "ce013625030ba8dba906f756967f9e9ca394464a";
const EMPTY: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
const X55: &str = "e329c5109ce10a7367561757d2f5a053c528f11e";
const X64: &str = "2036367ceafc6ad317a509db8f6b9c2773f731e0";
const X300000: &str = "78184600f2186f035fb38be57b32552c8659bf50";
const SAME: &str = "5a66c000ab56fb7018b5ec24cdb24c94c00e2142";

struct Entry {
    path: &'static str,
    mode: u32,
    name: &'static str,
    len: u32,
    stage: u8,
}
fn entry(path: &'static str, mode: u32, name: &'static str, len: u32) -> Entry {
    Entry {
        path,
        mode,
        name,
        len,
        stage: 0,
    }
}
fn staged(path: &'static str, stage: u8) -> Entry {
    Entry {
        stage,
        ..entry(path, FILE, HELLO, 6)
    }
}

/// An index of `entries` with the stat data `stat` gives each, and `tail`
/// after them: its extensions and checksum.
fn index(
    version: u32,
    entries: &[Entry],
    stat: impl Fn(&Entry) -> [u32; 10],
    tail: &[u8],
) -> Vec<u8> {
    let mut bytes = b"DIRC".to_vec();
    bytes.extend(version.to_be_bytes());
    bytes.extend((entries.len() as u32).to_be_bytes());
    let mut before = "";
    for entry in entries {
        let start = bytes.len();
        bytes.extend(stat(entry).iter().flat_map(|word| word.to_be_bytes()));
        bytes.extend(
            (0..20).map(|at| u8::from_str_radix(&entry.name[at * 2..at * 2 + 2], 16).unwrap()),
        );
        let extended = if version == 2 { 0 } else { 0x40 };
        bytes.extend([extended | (entry.stage << 4), entry.path.len() as u8]);
        if version > 2 {
            // `git add --intent-to-add`'s neighbour: a bit git keeps here.
            bytes.extend([0, 0]);
        }
        if version == 4 {
            let same = before.bytes().zip(entry.path.bytes());
            let kept = same.take_while(|(a, b)| a == b).count();
            // Over 127, a length takes two bytes of git's own encoding.
            let cut = before.len() - kept;
            if cut > 127 {
                bytes.push(128 | (cut / 128 - 1) as u8);
            }
            bytes.push((cut % 128) as u8);
            bytes.extend(entry.path[kept..].bytes().chain([0]));
        } else {
            bytes.extend(entry.path.bytes());
            let len = bytes.len() - start;
            bytes.resize(start + (len + 8) / 8 * 8, 0);
        }
        before = entry.path;
    }
    bytes.extend(tail);
    bytes
}
/// What git writes for a checksum under `index.skipHash`.
const UNCHECKED: [u8; 20] = [0; 20];

fn elsewhere(entry: &Entry) -> [u32; 10] {
    let mut stat = [ELSEWHERE; 10];
    (stat[6], stat[9]) = (entry.mode, entry.len);
    stat
}
/// An entry git compares by content, however little of its stat data it is
/// told to look at.
fn unknown(entry: &Entry) -> [u32; 10] {
    let mut stat = [0; 10];
    stat[6] = entry.mode;
    stat
}
/// An entry whose file a mount shows with inode number `inode`.
fn shown(entry: &Entry, inode: u32) -> [u32; 10] {
    let time = WRITTEN as u32;
    [time, 5, time, 5, 0, inode, entry.mode, 501, 20, entry.len]
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
    at(path, WRITTEN);
}
/// Sets the time of the file at `path`, five nanoseconds past `seconds`.
fn at(path: &Path, seconds: u64) {
    let time = UNIX_EPOCH + Duration::new(seconds, 5);
    File::open(path).unwrap().set_modified(time).unwrap();
}

/// One imported source and what it holds.
struct Imported {
    store: Storage,
    done: Initialized,
}
impl Imported {
    fn new(fixture: &Fixture) -> Self {
        let store = support::storage(Arc::new(MemoryMetadata::default()));
        let done = fixture.run(&store, &MemoryHistory::default());
        Self { store, done }
    }
    /// [`Self::new`] over a backing whose files are to lie in `place`.
    fn placed_in(place: PathBuf, fixture: &Fixture) -> Self {
        let store = support::storage(Arc::new(MemoryMetadata::default()));
        let acquisition = MemoryAcquisition::placed_in(place);
        let done = fixture.run_with(&store, &MemoryHistory::default(), &acquisition);
        Self { store, done }
    }
    /// The bytes of the file at `path` and its modification time in seconds.
    fn file(&self, path: &str) -> (Vec<u8>, i64) {
        let reader = self.store.reader().unwrap();
        let root = FilesystemRootId(self.done.root);
        let mut view = FilesystemRead::new(&reader, root).unwrap();
        let inode = view
            .resolve(&LogicalPath::new(path).unwrap())
            .unwrap()
            .value;
        let mut work = AttributeReadWork::default();
        let metadata = read_portable(&reader, inode.metadata_root, inode.kind, &mut work).unwrap();
        let mut bytes = Vec::new();
        Timing::disabled("read", |scope| {
            read_all(&reader, inode.content_root, &mut bytes, scope.child("file"))
        })
        .0
        .unwrap();
        (bytes, metadata.mtime_seconds)
    }
    /// The inode number a mount shows for `path`.
    fn inode(&self, path: &str) -> u32 {
        let reader = self.store.reader().unwrap();
        let root = FilesystemRootId(self.done.root);
        let mut view = FilesystemRead::new(&reader, root).unwrap();
        let serial = view
            .resolve(&LogicalPath::new(path).unwrap())
            .unwrap()
            .serial;
        inode_number(self.done.root_serial, serial).unwrap() as u32
    }
}

#[test]
fn an_entry_records_what_a_mount_shows_when_its_file_is_its_object() {
    for version in [2, 3, 4] {
        let fixture = Fixture::new(0);
        let source = &fixture.source;
        let deep: &str = "run/a-directory-whose-name-is-long-enough-that-the-next-path-drops-more-than-127-bytes-of-this-one/and-another-of-forty-bytes-inside-it/tool";
        for (path, bytes) in [
            ("empty", Vec::new()),
            ("large", vec![b'x'; 300_000]),
            ("longer", b"hello, world\n".to_vec()),
            ("other", b"HELLO\n".to_vec()),
            (deep, vec![b'x'; 64]),
            ("same", b"hello\n".to_vec()),
            ("x55", vec![b'x'; 55]),
        ] {
            write(&source.join(path), &bytes);
        }
        fs::set_permissions(source.join(deep), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("same", source.join("link")).unwrap();
        let entries = [
            staged("both", 1),
            staged("both", 2),
            staged("both", 3),
            entry("empty", FILE, EMPTY, 0),
            entry("gone", FILE, HELLO, 6),
            entry("large", FILE, X300000, 300_000),
            entry("link", LINK, SAME, 4),
            entry("longer", FILE, HELLO, 6),
            entry("module", REPOSITORY, HELLO, 0),
            entry("other", FILE, HELLO, 6),
            entry(deep, PROGRAM, X64, 64),
            entry("same", FILE, HELLO, 6),
            entry("x55", FILE, X55, 55),
        ];
        let tail = [b"TREE\0\0\0\x03abc".as_slice(), &UNCHECKED].concat();
        write(
            &source.join(".git/index"),
            &index(version, &entries, elsewhere, &tail),
        );
        at(&source.join(".git/index"), INDEXED);
        let imported = Imported::new(&fixture);
        let link = fs::symlink_metadata(source.join("link")).unwrap();
        let expected = index(
            version,
            &entries,
            |entry| match entry.path {
                "both" | "module" => elsewhere(entry),
                "gone" | "other" | "longer" => unknown(entry),
                "link" => {
                    use std::os::unix::fs::MetadataExt;
                    let mut stat = shown(entry, imported.inode("link"));
                    (stat[0], stat[1]) = (link.mtime() as u32, link.mtime_nsec() as u32);
                    (stat[2], stat[3]) = (stat[0], stat[1]);
                    stat
                }
                path => shown(entry, imported.inode(path)),
            },
            &tail,
        );
        assert_eq!(imported.file(".git/index").0, expected, "version {version}");
    }
}

/// A nested repository, a submodule and a linked worktree have an index of
/// their own; the last two only a mount can open when `gitdir` is relative.
#[test]
fn every_index_a_mount_can_open_is_found() {
    let fixture = Fixture::new(0);
    let source = &fixture.source;
    let tracked = [entry("same", FILE, HELLO, 6)];
    let elsewhere = index(2, &tracked, elsewhere, &UNCHECKED);
    let absolute = format!("gitdir: {}/.git/worktrees/b\n", source.display());
    for (tree, link, file) in [
        ("nested", None, "nested/.git/index"),
        (
            "lib/module",
            Some("gitdir: ../../.git/modules/lib/module\n"),
            ".git/modules/lib/module/index",
        ),
        (
            "a",
            Some("gitdir: ../.git/worktrees/a"),
            ".git/worktrees/a/index",
        ),
        ("b", Some(absolute.as_str()), ".git/worktrees/b/index"),
        (
            "c",
            Some("gitdir: ../../outside\n"),
            ".git/worktrees/c/index",
        ),
    ] {
        write(&source.join(tree).join("same"), b"hello\n");
        write(&source.join(file), &elsewhere);
        if let Some(link) = link {
            write(&source.join(tree).join(".git"), link.as_bytes());
        }
    }
    let imported = Imported::new(&fixture);
    for (tree, file) in [
        ("nested", "nested/.git/index"),
        ("lib/module", ".git/modules/lib/module/index"),
        ("a", ".git/worktrees/a/index"),
    ] {
        let inode = imported.inode(&format!("{tree}/same"));
        let expected = index(2, &tracked, |entry| shown(entry, inode), &UNCHECKED);
        assert_eq!(imported.file(file).0, expected, "{tree}");
    }
    for file in [".git/worktrees/b/index", ".git/worktrees/c/index"] {
        assert_eq!(imported.file(file).0, elsewhere, "{file}");
    }
}

#[test]
fn a_file_that_is_no_whole_index_is_imported_as_it_is() {
    let fixture = Fixture::new(0);
    let tracked = [entry("same", FILE, HELLO, 6)];
    let whole = |version, tail: &[u8]| index(version, &tracked, elsewhere, tail);
    let mut cut = whole(2, &UNCHECKED);
    cut.remove(20);
    let mut more = whole(2, &UNCHECKED);
    more[11] = 2;
    // Object names and checksum of 32 bytes, and what then fills the entry.
    let mut sha256 = whole(2, &[0; 32]);
    sha256.drain(78..82);
    sha256.splice(72..72, [ELSEWHERE as u8; 12]);
    let files = [
        ("empty", Vec::new()),
        (
            "text",
            b"not an index, but longer than an index's head and checksum".to_vec(),
        ),
        ("checksum", whole(2, &[1; 20])),
        ("version", whole(5, &UNCHECKED)),
        (
            "split",
            whole(2, &[b"link\0\0\0\0".as_slice(), &UNCHECKED].concat()),
        ),
        (
            "extension",
            whole(2, &[b"TREE\0\0\0\x09".as_slice(), &UNCHECKED].concat()),
        ),
        ("cut", cut),
        ("more", more),
        ("sha256", sha256),
    ];
    for (tree, bytes) in &files {
        let tree = fixture.source.join(tree);
        write(&tree.join("same"), b"hello\n");
        write(&tree.join(".git/index"), bytes);
        at(&tree.join(".git/index"), WRITTEN);
    }
    // The first and the last one read are whole: theirs are found.
    let around = ["a", "z"];
    for tree in around {
        let tree = fixture.source.join(tree);
        write(&tree.join("same"), b"hello\n");
        write(&tree.join(".git/index"), &whole(2, &UNCHECKED));
        at(&tree.join(".git/index"), INDEXED);
    }
    let imported = Imported::new(&fixture);
    for (tree, bytes) in files {
        let file = imported.file(&format!("{tree}/.git/index"));
        assert_eq!(file, (bytes, WRITTEN as i64), "{tree}");
    }
    for tree in around {
        let inode = imported.inode(&format!("{tree}/same"));
        let file = imported.file(&format!("{tree}/.git/index")).0;
        let stat = |entry: &Entry| shown(entry, inode);
        assert_eq!(file, index(2, &tracked, stat, &UNCHECKED), "{tree}");
    }
}

/// The same for one that is all the source has, and for one that is whole but
/// cannot be copied.
#[test]
fn an_index_alone_in_its_source_is_imported_as_it_is() {
    let tracked = [entry("same", FILE, HELLO, 6)];
    let whole = |tail: &[u8]| index(2, &tracked, elsewhere, tail);
    let split = whole(&[b"link\0\0\0\0".as_slice(), &UNCHECKED].concat());
    for (bytes, copied) in [(split, true), (whole(&UNCHECKED), false)] {
        let fixture = Fixture::new(0);
        write(&fixture.source.join("same"), b"hello\n");
        write(&fixture.source.join(".git/index"), &bytes);
        // No file is made in what is no directory.
        let place = fixture.path.join("place");
        match copied {
            true => fs::create_dir(&place).unwrap(),
            false => fs::write(&place, b"").unwrap(),
        }
        let imported = Imported::placed_in(place, &fixture);
        assert_eq!(imported.file(".git/index"), (bytes, WRITTEN as i64));
    }
}

/// A source without a repository makes no copy file, so it needs no writable
/// place for one: a file where a directory would be is no obstacle.
#[test]
fn a_source_without_an_index_needs_no_place_for_copies() {
    let fixture = Fixture::new(2);
    let place = fixture.path.join("place");
    fs::write(&place, b"").unwrap();
    let imported = Imported::placed_in(place, &fixture);
    for (path, bytes) in &fixture.expected {
        assert_eq!(&imported.file(path).0, bytes, "{path}");
    }
}

/// git reads a file again that is not older than its index, so an index as
/// old as a file it was written with moves behind it, never past the import.
#[test]
fn an_index_is_newer_than_the_files_it_vouches_for() {
    let fixture = Fixture::new(0);
    let begun = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let tracked = [entry("same", FILE, HELLO, 6)];
    let elsewhere = index(2, &tracked, elsewhere, &UNCHECKED);
    let cases = [
        ("later", WRITTEN, INDEXED),
        ("as-old", WRITTEN, WRITTEN),
        ("future", begun + 1_000_000, WRITTEN),
    ];
    for (tree, file, indexed) in cases {
        let tree = fixture.source.join(tree);
        write(&tree.join("same"), b"hello\n");
        at(&tree.join("same"), file);
        write(&tree.join(".git/index"), &elsewhere);
        at(&tree.join(".git/index"), indexed);
    }
    let imported = Imported::new(&fixture);
    let time = |tree: &str| imported.file(&format!("{tree}/.git/index")).1 as u64;
    assert_eq!(time("later"), INDEXED);
    assert_eq!(time("as-old"), WRITTEN + 1);
    let ended = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!((begun..=ended).contains(&time("future")));
}

/// Files as new as the import: their index moves behind them all the same, for
/// no mount can change a file before the import is published. A file changed
/// in the second of its `git add`, to as many other bytes, has the stat data
/// its entry records; it stays one git compares, however new the index is.
#[test]
fn an_index_moves_behind_files_written_after_the_import_began() {
    use std::os::unix::fs::MetadataExt;
    let seconds = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let fixture = Fixture::new(0);
    let new = seconds().as_secs() + 1;
    for (path, bytes) in [("edited", b"HELLO\n"), ("same", b"hello\n")] {
        write(&fixture.source.join(path), bytes);
        at(&fixture.source.join(path), new);
    }
    let edited = fs::metadata(fixture.source.join("edited")).unwrap();
    let tracked = [
        entry("edited", FILE, HELLO, 6),
        entry("same", FILE, HELLO, 6),
    ];
    let recorded = |entry: &Entry| {
        if entry.path == "same" {
            return elsewhere(entry);
        }
        let time = [edited.ctime(), edited.ctime_nsec(), edited.mtime(), 5];
        let [c, cn, m, mn] = time.map(|time| time as u32);
        let inode = [edited.dev() as u32, edited.ino() as u32];
        let (uid, gid) = (edited.uid(), edited.gid());
        [c, cn, m, mn, inode[0], inode[1], entry.mode, uid, gid, 6]
    };
    let written = fixture.source.join(".git/index");
    write(&written, &index(2, &tracked, recorded, &UNCHECKED));
    at(&written, new);
    let acquisition = MemoryAcquisition::default();
    acquisition.before("put_entries", 1, move || {
        let over = Duration::from_secs(new + 1);
        std::thread::sleep(over.saturating_sub(seconds()));
    });
    let store = support::storage(Arc::new(MemoryMetadata::default()));
    let done = fixture.run_with(&store, &MemoryHistory::default(), &acquisition);
    let imported = Imported { store, done };
    let inode = imported.inode("same");
    let expected = index(
        2,
        &tracked,
        |entry| match entry.path {
            "same" => {
                let time = new as u32;
                [time, 5, time, 5, 0, inode, entry.mode, 501, 20, entry.len]
            }
            _ => unknown(entry),
        },
        &UNCHECKED,
    );
    assert_eq!(imported.file(".git/index"), (expected, new as i64 + 1));
}

/// git does not look at a file whose stat data is the entry's and older than
/// the index; nor does Init. The object of these entries is no file's here,
/// which tells an entry taken over from one compared.
#[test]
fn an_entry_that_matches_in_the_source_is_not_compared_again() {
    use std::os::unix::fs::MetadataExt;
    let fixture = Fixture::new(0);
    let tracked = [entry("same", FILE, SAME, 6)];
    // Another inode number in the entry; and a copy of another file, the one
    // the entry records, with or without what that one's evidence was.
    let cases = [
        ("clean", INDEXED, 0, true),
        ("as-old", WRITTEN, 0, false),
        ("another", INDEXED, 1, false),
        ("copied", INDEXED, 0, true),
        ("copied-without", INDEXED, 0, false),
    ];
    for (tree, indexed, other, _) in cases {
        let copied = tree.starts_with("copied");
        let tree = fixture.source.join(tree);
        write(&tree.join("same"), b"hello\n");
        let mut file = fs::metadata(tree.join("same")).unwrap();
        if copied {
            let source = fixture.source.join(".source");
            write(&source, b"hello\n");
            file = fs::metadata(&source).unwrap();
            if tree.ends_with("copied") {
                let (seconds, nanoseconds) = evidence_time(evidence(&file));
                let time = UNIX_EPOCH + Duration::new(seconds as u64, nanoseconds as u32);
                let copy = File::options().write(true).open(tree.join("same"));
                let times = fs::FileTimes::new().set_accessed(time);
                copy.unwrap().set_times(times).unwrap();
            }
        }
        let recorded = |entry: &Entry| {
            let inode = file.ino() + other;
            let times = [file.ctime(), file.ctime_nsec(), file.mtime(), 5];
            let [c, cn, m, mn] = times.map(|time| time as u32);
            let (uid, gid) = (file.uid(), file.gid());
            let inode = [file.dev() as u32, inode as u32];
            [c, cn, m, mn, inode[0], inode[1], entry.mode, uid, gid, 6]
        };
        write(
            &tree.join(".git/index"),
            &index(2, &tracked, recorded, &UNCHECKED),
        );
        at(&tree.join(".git/index"), indexed);
    }
    let imported = Imported::new(&fixture);
    for (tree, _, _, taken) in cases {
        let inode = imported.inode(&format!("{tree}/same"));
        let stat = |entry: &Entry| match taken {
            true => shown(entry, inode),
            false => unknown(entry),
        };
        let file = imported.file(&format!("{tree}/.git/index")).0;
        assert_eq!(file, index(2, &tracked, stat, &UNCHECKED), "{tree}");
    }
}

/// More files than chains are needed for two entries of one chain: every one
/// is found.
#[test]
fn the_entries_of_one_chain_are_all_found() {
    let fixture = Fixture::new(0);
    let paths: Vec<&'static str> = (0..2000).map(|n| &*format!("{n:04}").leak()).collect();
    let tracked: Vec<Entry> = paths
        .iter()
        .map(|path| entry(path, FILE, HELLO, 6))
        .collect();
    for path in &paths {
        write(&fixture.source.join(path), b"hello\n");
    }
    write(
        &fixture.source.join(".git/index"),
        &index(2, &tracked, elsewhere, &UNCHECKED),
    );
    let imported = Imported::new(&fixture);
    let first = imported.inode("0000");
    let stat = |entry: &Entry| shown(entry, first + entry.path.parse::<u32>().unwrap());
    let file = imported.file(".git/index").0;
    assert_eq!(file, index(2, &tracked, stat, &UNCHECKED));
}

/// The checksum an index has is right again after its entries changed. Both
/// are computed outside this repository.
#[test]
fn an_index_with_a_checksum_keeps_a_right_one() {
    let fixture = Fixture::new(0);
    let tracked = [entry("same", FILE, HELLO, 6)];
    let checksum = |hex: &str| -> Vec<u8> {
        let byte = |at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
        (0..40).step_by(2).map(byte).collect()
    };
    let before = checksum("b79942a9acb01d55ef60afdc01e4f62b4d0f5b59");
    write(&fixture.source.join("same"), b"hello\n");
    let path: PathBuf = fixture.source.join(".git/index");
    write(&path, &index(2, &tracked, elsewhere, &before));
    let imported = Imported::new(&fixture);
    assert_eq!(imported.inode("same"), 4);
    let after = checksum("06538e46ba54ac3510fc11bd936c63a40551b28a");
    let expected = index(2, &tracked, |entry| shown(entry, 4), &after);
    assert_eq!(imported.file(".git/index").0, expected);
}
