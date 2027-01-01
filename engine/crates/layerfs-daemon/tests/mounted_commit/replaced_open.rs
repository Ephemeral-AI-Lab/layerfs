//! Real kernel mounts: what a program gets that opens a path while a merge
//! that replaced or removed the file is being installed.
//!
//! The window is from the install, when the daemon has the new base, to the
//! notification that takes the name out of the kernel. A mount without
//! writeback is asked no OPEN, so nothing refuses a file that is gone when the
//! kernel opens it from its own memory; the Commit has to make the kernel ask
//! for the file first. The programs run in the window itself, on the Commit's
//! thread, right after its install.
#![cfg(target_os = "linux")]
use crate::mounted::COMMAND;
use crate::rig::{bash_in, passed, root, Rig};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use std::{
    cell::Cell,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

fn files(source: &Path) {
    for folder in ["f", "dir", "dir/in", "gone"] {
        fs::create_dir(source.join(folder)).unwrap();
    }
    for name in [
        "read", "fstat", "append", "path", "stat", "removed", "link", "held", "other", "cut",
    ] {
        fs::write(source.join("f").join(name), format!("old {name}\n")).unwrap();
    }
    fs::write(source.join("f/two"), "old, by two names\n").unwrap();
    fs::hard_link(source.join("f/two"), source.join("dir/in/two")).unwrap();
    fs::hard_link(source.join("f/two"), source.join("two")).unwrap();
    fs::write(source.join("f/run"), "#!/bin/sh\necho old\n").unwrap();
    fs::set_permissions(source.join("f/run"), fs::Permissions::from_mode(0o755)).unwrap();
    for path in ["dir/a", "dir/in/b", "gone/c"] {
        fs::write(source.join(path), format!("old {path}\n")).unwrap();
    }
}
/// Every file is replaced by a rename over it, as git and editors save, and
/// the folders by new ones of the same name.
const CHANGE: &str = r#"set -e
for n in read fstat append path stat link held other cut; do echo "new and longer $n" > f/.n; mv f/.n f/$n; done
printf '#!/bin/sh\necho new\n' > f/.n; chmod 755 f/.n; mv f/.n f/run
rm f/removed
rm f/two two; echo 'new f/two' > f/two; echo 'new two' > two
mkdir -p .d/in; echo 'new dir/a' > .d/a; echo 'new dir/in/b' > .d/in/b; echo 'new dir/in/two' > .d/in/two; echo more > .d/more; rm -r dir; mv .d dir
rm -r gone"#;

fn text(file: std::io::Result<File>) -> String {
    let mut text = String::new();
    match file.and_then(|mut file| file.read_to_string(&mut text)) {
        Ok(_) => text.trim_end().to_owned(),
        Err(error) => error.to_string(),
    }
}
fn read(path: impl AsRef<Path>) -> String {
    text(File::open(path))
}
fn names(folder: &Path) -> String {
    let listed = fs::read_dir(folder).and_then(|entries| {
        entries
            .map(|entry| entry.map(|entry| entry.file_name().into_string().unwrap()))
            .collect::<Result<Vec<_>, _>>()
    });
    match listed {
        Ok(mut names) => {
            names.sort();
            names.join(" ")
        }
        Err(error) => error.to_string(),
    }
}
/// A descriptor of the path alone, which opens nothing.
fn named(path: &Path) -> File {
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(nix::libc::O_PATH);
    options.open(path).unwrap()
}
/// `path` from an open folder.
fn below(folder: &File, path: &str) -> std::io::Result<File> {
    let path = format!("/proc/self/fd/{}/{path}", folder.as_raw_fd());
    File::open(path)
}

/// What the kernel knows before the merge, and nothing it read: a page it
/// holds would be read without a question.
struct Known {
    root: PathBuf,
    folder: File,
    gone: File,
    path: File,
    held: File,
}
impl Known {
    fn new(root: &Path) -> Self {
        for folder in ["", "f", "dir", "dir/in", "gone"] {
            for entry in fs::read_dir(root.join(folder)).unwrap() {
                let path = entry.unwrap().path();
                fs::symlink_metadata(&path).unwrap();
            }
        }
        Self {
            folder: File::open(root.join("dir")).unwrap(),
            gone: File::open(root.join("gone")).unwrap(),
            path: named(&root.join("f/path")),
            held: File::open(root.join("f/held")).unwrap(),
            root: root.to_owned(),
        }
    }
    /// Every way in, and what it gave.
    fn tried(&self) -> (Vec<(&'static str, String)>, File) {
        let at = |path: &str| self.root.join(path);
        let size = |found: std::io::Result<fs::Metadata>| match found {
            Ok(found) => format!("{} bytes", found.size()),
            Err(error) => error.to_string(),
        };
        let run = Command::new(at("f/run")).output();
        let inside = Command::new("cat").arg("a").current_dir(at("dir")).output();
        let said = |output: std::io::Result<std::process::Output>| match output {
            Ok(output) => String::from_utf8([output.stdout, output.stderr].concat()).unwrap(),
            Err(error) => error.to_string(),
        };
        let fstat = File::open(at("f/fstat")).and_then(|file| file.metadata());
        let again = format!("/proc/self/fd/{}", self.path.as_raw_fd());
        let appended = OpenOptions::new()
            .append(true)
            .open(at("f/append"))
            .unwrap();
        let tried = vec![
            ("open and read", read(at("f/read"))),
            ("open and fstat", size(fstat)),
            ("stat", size(fs::symlink_metadata(at("f/stat")))),
            ("run", said(run).trim_end().to_owned()),
            ("read a removed file", read(at("f/removed"))),
            ("read a file of three names", read(at("f/two"))),
            ("read its second name", read(at("dir/in/two"))),
            ("read its third name", read(at("two"))),
            ("read in a replaced folder", read(at("dir/a"))),
            ("read two folders down", read(at("dir/in/b"))),
            ("read in a removed folder", read(at("gone/c"))),
            ("list a replaced folder", names(&at("dir"))),
            ("list a removed folder", names(&at("gone"))),
            (
                "go into a replaced folder",
                said(inside).trim_end().to_owned(),
            ),
            (
                "read from an open replaced folder",
                text(below(&self.folder, "a")),
            ),
            (
                "read from an open removed folder",
                text(below(&self.gone, "c")),
            ),
            ("fstat of a path descriptor", size(self.path.metadata())),
            ("open a path descriptor again", read(again)),
            ("read a descriptor from before", held(&self.held)),
        ];
        (tried, appended)
    }
}
fn held(file: &File) -> String {
    use std::os::unix::fs::FileExt;
    let mut bytes = [0; 64];
    match file.read_at(&mut bytes, 0) {
        Ok(read) => String::from_utf8_lossy(&bytes[..read])
            .trim_end()
            .to_owned(),
        Err(error) => error.to_string(),
    }
}

/// The answers of every way in, asked in the window or after the Commit.
fn answers(in_window: bool) -> Vec<(&'static str, String)> {
    let rig = Rig::built(&format!("replaced-open-{in_window}"), files);
    let (a, b) = (rig.mount(1), rig.mount(2));
    let known = Known::new(root(&a));
    passed(&bash_in(COMMAND, root(&b), CHANGE), "the change");
    rig.commit(b.token).unwrap();
    passed(&bash_in(COMMAND, root(&a), "echo own > own"), "its own");

    let known = std::rc::Rc::new(known);
    let window = std::rc::Rc::new(Cell::new(None));
    let (during, into, recording) = (known.clone(), window.clone(), Recording::start());
    mark_phases(Some(Box::new(move |name, end| {
        if in_window && (name, end) == ("install", true) {
            into.set(Some(during.tried()));
        }
    })));
    let committed = rig.commit(a.token);
    mark_phases(None);
    drop(recording);
    committed.unwrap();
    let (tried, mut appended) = window.take().unwrap_or_else(|| {
        assert!(!in_window, "the install was reached");
        known.tried()
    });
    for (way, found) in &tried {
        println!("REPLACED_OPEN window={in_window} {way}: {found}");
    }
    // The new file takes the bytes.
    appended.write_all(b"appended\n").unwrap();
    drop(appended);
    let text = fs::read_to_string(root(&a).join("f/append")).unwrap();
    assert_eq!(text, "new and longer append\nappended\n");
    drop(known);
    rig.unmount(&a);
    rig.unmount(&b);
    rig.finish();
    tried
}

/// An open with `O_TRUNC` looks up the path before the install and sends its
/// SETATTR, which waits for it: the kernel walks the path again and the new
/// file is truncated. Through a descriptor from before the merge there is no
/// path to walk, and the file is gone.
#[test]
fn an_open_that_truncates_meets_the_install() {
    let rig = Rig::built("replaced-truncate", files);
    let (a, b) = (rig.mount(1), rig.mount(2));
    let path = root(&a).join("f/cut");
    let mut options = OpenOptions::new();
    let held = options.read(true).write(true).open(root(&a).join("f/held"));
    let held = held.unwrap();
    passed(&bash_in(COMMAND, root(&b), CHANGE), "the change");
    rig.commit(b.token).unwrap();
    passed(&bash_in(COMMAND, root(&a), "echo own > own"), "its own");

    let opened = std::rc::Rc::new(Cell::new(None));
    let (into, recording) = (opened.clone(), Recording::start());
    let at = path.clone();
    mark_phases(Some(Box::new(move |name, end| {
        if (name, end) == ("install", false) {
            // The Workspace holds changes back until the install is done.
            let at = at.clone();
            into.set(Some(std::thread::spawn(move || {
                OpenOptions::new().write(true).truncate(true).open(at)
            })));
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    })));
    let committed = rig.commit(a.token);
    mark_phases(None);
    drop(recording);
    committed.unwrap();
    let opened = opened.take().expect("the install was reached").join();
    let mut opened = opened.unwrap().unwrap();
    assert_eq!(fs::metadata(&path).unwrap().size(), 0);
    opened.write_all(b"cut\n").unwrap();
    drop(opened);
    assert_eq!(read(&path), "cut");

    let mode = fs::Permissions::from_mode(0o600);
    for (way, done) in [
        ("ftruncate", held.set_len(0)),
        ("fchmod", held.set_permissions(mode)),
        ("futimens", held.set_modified(std::time::UNIX_EPOCH)),
    ] {
        let found = done.unwrap_err().raw_os_error();
        assert_eq!(found, Some(nix::libc::ENOENT), "{way}");
    }
    drop(held);
    rig.unmount(&a);
    rig.unmount(&b);
    rig.finish();
}

#[test]
fn a_path_opened_while_a_merge_is_installed_reads_the_new_file() {
    const STALE: &str = "Stale file handle (os error 116)";
    const MISSING: &str = "No such file or directory (os error 2)";
    let expected = [
        ("open and read", "new and longer read"),
        ("open and fstat", "21 bytes"),
        ("stat", "20 bytes"),
        ("run", "new"),
        ("read a removed file", MISSING),
        ("read a file of three names", "new f/two"),
        ("read its second name", "new dir/in/two"),
        ("read its third name", "new two"),
        ("read in a replaced folder", "new dir/a"),
        ("read two folders down", "new dir/in/b"),
        ("read in a removed folder", MISSING),
        ("list a replaced folder", "a in more"),
        ("list a removed folder", MISSING),
        ("go into a replaced folder", "new dir/a"),
        ("read from an open replaced folder", STALE),
        ("read from an open removed folder", STALE),
        ("fstat of a path descriptor", STALE),
        ("open a path descriptor again", STALE),
        ("read a descriptor from before", STALE),
    ];
    for in_window in [false, true] {
        for ((way, found), expected) in answers(in_window).iter().zip(expected) {
            // No path: the kernel answers this one itself until the
            // notification after the install.
            let held = in_window && *way == "fstat of a path descriptor";
            let expected = if held { (*way, "9 bytes") } else { expected };
            let when = if in_window {
                "in the window"
            } else {
                "after it"
            };
            assert_eq!((*way, found.as_str()), expected, "{when}");
        }
    }
}
