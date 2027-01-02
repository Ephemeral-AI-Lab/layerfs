//! The writer of staged records (`staged::Writer`), for an export (strict)
//! and for a folder copy: every record lands in its own folder however the
//! records jump about, and none goes through a link.
use layerfs_store::data::project::init::staged::{self, Writer};
use layerfs_store::data::project::init::tree::Record;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lfs-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn folder(path: &str) -> Record<'_> {
    let path = path.as_bytes();
    Record::Directory { path }
}
fn piece<'a>(path: &'a str, offset: u64, bytes: &'a [u8]) -> Record<'a> {
    let path = path.as_bytes();
    Record::Write {
        path,
        offset,
        bytes,
    }
}
fn link<'a>(path: &'a str, target: &'a str) -> Record<'a> {
    let (path, target) = (path.as_bytes(), target.as_bytes());
    Record::Link { path, target }
}
fn meta(path: &str, mode: u32, seconds: i64) -> Record<'_> {
    Record::Meta {
        path: path.as_bytes(),
        mode,
        seconds,
        nanoseconds: 7,
        evidence: None,
    }
}

/// Every entry below `dir`: its mode, whole-second time, and what it holds.
fn shown(dir: &Path) -> BTreeMap<PathBuf, (u32, i64, Vec<u8>)> {
    let (mut all, mut pending) = (BTreeMap::new(), vec![dir.to_owned()]);
    while let Some(at) = pending.pop() {
        let meta = fs::symlink_metadata(&at).unwrap();
        let mut held = Vec::new();
        if meta.is_symlink() {
            held = fs::read_link(&at).unwrap().as_os_str().as_bytes().to_vec();
        } else if meta.is_dir() {
            pending.extend(fs::read_dir(&at).unwrap().map(|e| e.unwrap().path()));
        } else {
            held = fs::read(&at).unwrap();
        }
        let mode = if meta.is_symlink() { 0 } else { meta.mode() };
        let path = at.strip_prefix(dir).unwrap().to_owned();
        all.insert(path, (mode & 0o7777, meta.mtime(), held));
    }
    all
}

#[test]
fn records_land_in_their_own_folders_in_any_order() {
    let temp = TempDir::new("staged_orders");
    // names that start alike, and folders left and come back to
    let deep: Vec<String> = (1..=20).map(|n| ["d"; 20][..n].join("/")).collect();
    let mut folders = vec!["a", "a/b", "a/b/c", "a/bb", "a/bb/c", "ab", "ab/b", "b"];
    folders.extend(deep.iter().map(String::as_str));
    let mut data: Vec<(String, String)> = Vec::new();
    for at in folders.iter().chain(&[""]) {
        let base = if at.is_empty() {
            String::new()
        } else {
            format!("{at}/")
        };
        data.push((format!("{base}f"), format!("file of {at}")));
    }
    let times = |writer: &mut Writer| {
        for (n, (file, _)) in data.iter().enumerate() {
            writer.write(meta(file, 0o640, n as i64)).unwrap();
        }
        for (n, at) in folders.iter().enumerate().rev() {
            writer.write(meta(&format!("{at}/l"), 0, 50)).unwrap();
            writer.write(meta(at, 0o555, 100 + n as i64)).unwrap();
        }
        writer.write(meta("", 0o750, 200)).unwrap();
    };
    let strict = temp.path().join("strict");
    fs::create_dir(&strict).unwrap();
    let mut writer = Writer::open(&strict, true).unwrap();
    for at in &folders {
        writer.write(folder(at)).unwrap();
        writer.write(link(&format!("{at}/l"), "../f")).unwrap();
    }
    for (file, text) in &data {
        writer.write(piece(file, 0, &text.as_bytes()[..3])).unwrap();
    }
    for (file, text) in &data {
        writer.write(piece(file, 3, &text.as_bytes()[3..])).unwrap();
    }
    times(&mut writer);
    let want = shown(&strict);
    assert_eq!(want.len(), 1 + 2 * folders.len() + data.len());
    for (file, text) in &data {
        assert_eq!(want[Path::new(file)].2, text.as_bytes(), "{file}");
    }
    assert_eq!(want[Path::new("a/bb/c")], (0o555, 104, Vec::new()));
    assert_eq!(want[Path::new("a/bb/l")], (0, 50, b"../f".to_vec()));
    assert_eq!(want[Path::new("")], (0o750, 200, Vec::new()));

    // a copy's records come in any order, and none waits for its folder
    for turn in 0..data.len() {
        let copy = temp.path().join(format!("copy{turn}"));
        fs::create_dir(&copy).unwrap();
        let mut writer = Writer::open(&copy, false).unwrap();
        for n in 0..data.len() {
            let (file, text) = &data[(n * 4 + turn) % data.len()];
            writer.write(piece(file, 3, &text.as_bytes()[3..])).unwrap();
            writer.write(piece(file, 0, &text.as_bytes()[..3])).unwrap();
        }
        for at in &folders {
            writer.write(link(&format!("{at}/l"), "../f")).unwrap();
            writer.write(folder(at)).unwrap();
        }
        times(&mut writer);
        assert_eq!(shown(&copy), want, "order {turn}");
    }
    for at in folders.iter().chain(&[""]) {
        for root in fs::read_dir(temp.path()).unwrap() {
            let at = root.unwrap().path().join(at);
            fs::set_permissions(at, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}

#[test]
fn no_record_goes_through_a_link() {
    for strict in [true, false] {
        let temp = TempDir::new("staged_links");
        let (dir, outside) = (temp.path().join("dir"), temp.path().join("outside"));
        for at in [&dir, &outside, &dir.join("a"), &dir.join("a/b")] {
            fs::create_dir(at).unwrap();
        }
        symlink(&outside, dir.join("out")).unwrap();
        fs::write(dir.join("file"), "").unwrap();
        let before = shown(&outside);
        let mut writer = Writer::open(&dir, strict).unwrap();
        let refused = |writer: &mut Writer, record: Record<'_>, at: &str| {
            let refusal = writer.write(record).unwrap_err();
            assert_eq!(refusal.code, "Failed", "{at}: {}", refusal.message);
            let want = format!("{} is not a directory", dir.join(at).display());
            assert_eq!(refusal.message, want, "strict: {strict}");
        };
        refused(&mut writer, piece("out/f", 0, b"x"), "out");
        refused(&mut writer, link("out/l", "x"), "out");
        refused(&mut writer, meta("out/f", 0o600, 1), "out");
        refused(&mut writer, folder("out/d/e"), "out");
        refused(&mut writer, piece("file/f", 0, b"x"), "file");
        // after a refusal the next record still finds its folder
        writer.write(piece("a/b/f", 0, b"one")).unwrap();

        // `a` is replaced while the writer is in `a/b`: what follows stays in
        // the folders it opened, and once it left them the link is refused
        fs::rename(dir.join("a"), dir.join("moved")).unwrap();
        symlink(&outside, dir.join("a")).unwrap();
        writer.write(piece("a/b/g", 0, b"two")).unwrap();
        writer.write(piece("a/f", 0, b"three")).unwrap();
        assert_eq!(fs::read(dir.join("moved/b/g")).unwrap(), b"two");
        assert_eq!(fs::read(dir.join("moved/f")).unwrap(), b"three");
        writer.write(piece("top", 0, b"")).unwrap();
        refused(&mut writer, piece("a/f", 0, b"x"), "a");

        // a link in the place of the file itself
        symlink(outside.join("new"), dir.join("moved/l")).unwrap();
        assert!(writer.write(piece("moved/l", 0, b"x")).is_err());
        // the link's own time, never its target's
        writer.write(meta("out", 0o777, 5)).unwrap();
        assert_eq!(shown(&outside), before, "strict: {strict}");
    }
}

#[test]
fn an_export_refuses_what_is_there_or_missing_and_every_odd_name() {
    let temp = TempDir::new("staged_refusals");
    let mut writer = Writer::open(temp.path(), true).unwrap();
    writer.write(folder("d")).unwrap();
    writer.write(piece("d/f", 0, b"abc")).unwrap();
    let mut code = |record| writer.write(record).unwrap_err().code;
    assert_eq!(code(folder("d")), "Conflict");
    assert_eq!(code(folder("d/f")), "Conflict");
    assert_eq!(code(piece("d/f", 0, b"x")), "Conflict");
    assert_eq!(code(link("d/f", "x")), "Conflict");
    assert_eq!(code(piece("d/f", 2, b"x")), "Failed", "a gap or overlap");
    assert_eq!(code(piece("none/f", 0, b"x")), "Failed");
    assert_eq!(code(meta("d/none", 0o600, 1)), "Failed");
    for odd in [
        "", "/", "/d", "d/", "d//f", ".", "..", "d/..", "../f", "d/./f", "d/\0",
    ] {
        assert_eq!(code(piece(odd, 0, b"x")), "Failed", "{odd:?}");
        assert_eq!(code(folder(odd)), "Failed", "{odd:?}");
    }
    // a path too long for a program to open is refused before it is made
    let name = "n".repeat(200);
    let mut long = String::from("d");
    while temp.path().join(&long).as_os_str().len() + 201 < libc::PATH_MAX as usize {
        long = format!("{long}/{name}");
        writer.write(folder(&long)).unwrap();
    }
    let refusal = writer.write(folder(&format!("{long}/{name}"))).unwrap_err();
    assert!(refusal.message.contains("too long"), "{}", refusal.message);
    assert_eq!(fs::read(temp.path().join("d/f")).unwrap(), b"abc");
    assert_eq!(fs::read_dir(temp.path().join(&long)).unwrap().count(), 0);
}

/// Below a link to a longer path, as `/tmp` is on macOS, all that was written
/// before a path got too long can be read and removed by its whole path.
#[test]
fn what_was_written_below_a_link_can_be_removed() {
    let temp = TempDir::new("staged-below-link");
    let far = temp.path().join("l".repeat(60));
    fs::create_dir(&far).unwrap();
    symlink(&far, temp.path().join("s")).unwrap();
    for strict in [true, false] {
        let dir = temp.path().join("s/copy");
        fs::create_dir(&dir).unwrap();
        let mut writer = Writer::open(&dir, strict).unwrap();
        // long names, so that its removal stays below the usual open files
        let name = "d".repeat(20);
        let mut at = name.clone();
        let refusal = loop {
            match writer.write(folder(&at)) {
                Ok(()) => assert!(dir.join(&at).is_dir()),
                Err(refusal) => break refusal,
            }
            at = format!("{at}/{name}");
        };
        assert!(refusal.message.contains("too long"), "{refusal:?}");
        staged::remove(&dir).unwrap();
        assert!(!dir.exists());
    }
}

/// A removal takes closed folders and every kind of entry with it, and
/// nothing that a link in the folder leads to.
#[test]
fn a_removal_takes_closed_folders_and_goes_through_no_link() {
    let temp = TempDir::new("staged-remove");
    let (dir, kept) = (temp.path().join("copy"), temp.path().join("kept"));
    fs::create_dir_all(kept.join("sub")).unwrap();
    fs::write(kept.join("sub/f"), b"kept").unwrap();
    fs::create_dir(&dir).unwrap();
    let deep = vec!["d"; 30].join("/");
    fs::create_dir_all(dir.join(&deep)).unwrap();
    for at in ["", "d", "d/d/d", deep.as_str()] {
        let at = dir.join(at);
        fs::write(at.join("f"), b"x").unwrap();
        symlink(&kept, at.join("folder")).unwrap();
        symlink(kept.join("sub/f"), at.join("file")).unwrap();
        for wide in 0..20 {
            fs::create_dir(at.join(format!("w{wide}"))).unwrap();
        }
    }
    for (at, mode) in [
        (deep.as_str(), 0o000),
        ("d/d/d", 0o500),
        ("d/w3", 0o300),
        ("", 0o100),
    ] {
        fs::set_permissions(dir.join(at), fs::Permissions::from_mode(mode)).unwrap();
    }
    staged::remove(&dir).unwrap();
    assert!(fs::symlink_metadata(&dir).is_err());
    assert_eq!(fs::read(kept.join("sub/f")).unwrap(), b"kept");
    // absent is done
    staged::remove(&dir).unwrap();
    // a link in the place of the folder is refused, and nothing is removed
    symlink(&kept, &dir).unwrap();
    assert!(staged::remove(&dir).is_err());
    assert_eq!(fs::read(kept.join("sub/f")).unwrap(), b"kept");
}

/// All that was written can be opened by its whole path once the folder has
/// its last name, a shorter or a longer one, also below a link, and no path
/// is refused that the system takes, however the name is written.
#[test]
fn no_path_is_too_long_after_the_rename() {
    let temp = TempDir::new("staged-rename");
    let far = temp.path().join("l".repeat(60));
    fs::create_dir(&far).unwrap();
    symlink(&far, temp.path().join("s")).unwrap();
    for parent in [temp.path().join("s"), far] {
        for name in [1, 32, 33, 200] {
            let (dir, dest) = (parent.join("t".repeat(32)), parent.join("n".repeat(name)));
            fs::create_dir(&dir).unwrap();
            let written = format!("{}//{}//", parent.display(), "n".repeat(name));
            let mut writer = Writer::open(&dir, true)
                .unwrap()
                .renamed_to(written.as_ref());
            let mut at = String::from("d");
            writer.write(folder(&at)).unwrap();
            // folders as far as they go, then names of one byte more each
            let step = "d".repeat(20);
            while writer.write(folder(&format!("{at}/{step}"))).is_ok() {
                at = format!("{at}/{step}");
            }
            let files: Vec<_> = (1..=step.len())
                .map(|len| format!("{at}/{}", "f".repeat(len)))
                .take_while(|file| writer.write(piece(file, 0, b"x")).is_ok())
                .collect();
            let longest = if name > 32 { &dest } else { &dir };
            let refused = longest.join(format!("{at}/{}", "f".repeat(files.len() + 1)));
            let told = fs::symlink_metadata(refused).unwrap_err();
            assert_eq!(told.raw_os_error(), Some(libc::ENAMETOOLONG), "{name}");
            fs::rename(&dir, &dest).unwrap();
            for file in &files {
                assert_eq!(fs::read(dest.join(file)).unwrap(), b"x", "{name}");
            }
            staged::remove(&dest).unwrap();
        }
    }
}
