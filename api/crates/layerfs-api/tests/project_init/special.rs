//! A folder that holds a named pipe, a socket or a name LayerFS cannot store
//! is refused by `project.init` in the same words, naming the entry, whether
//! the Store's calls run in this process or on another machine, and the
//! refusal leaves no project behind. So does a folder that holds its Store.
use super::worker::{call, home_with_box, init_args, place_store, t, tempdir};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

pub(super) fn store(home: &Path, name: &str) {
    let args = SdkValue::map([("name", t(name))]);
    call(home, "store.create", args, &mut |_| {}).unwrap_or_else(|e| panic!("store.create: {e:?}"));
}

pub(super) fn projects(home: &Path) -> SdkValue {
    let listed = call(home, "project.list", SdkValue::map([]), &mut |_| {});
    let listed = listed.unwrap_or_else(|e| panic!("project.list: {e:?}"));
    listed.get("items").cloned().unwrap_or_default()
}

/// A folder with ordinary entries, and `make` run on `sub/<name>` in it.
pub(super) fn folder(tag: &str, name: &str, make: impl FnOnce(&Path)) -> (PathBuf, PathBuf) {
    let folder = tempdir(tag);
    std::fs::create_dir(folder.join("sub")).unwrap();
    std::fs::write(folder.join("README.md"), "a file\n").unwrap();
    let odd = folder.join("sub").join(name);
    make(&odd);
    (folder, odd)
}

/// `project.init` of each folder is refused on both routes for its odd entry
/// with `words`, and no project is left. With the first folder's entry gone,
/// the same call adds the project.
fn refused_alike(tag: &str, cases: &[(PathBuf, PathBuf, &str)]) {
    // nothing serves `box`: the walk refuses before the machine is reached
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = home_with_box(&format!("{tag}-home"), &listener);
    store(&home, "here");
    store(&home, "there");
    place_store(&home, "there", "box");
    let init = |project: &str, folder: &Path| {
        call(
            &home,
            "project.init",
            init_args(project, folder),
            &mut |_| {},
        )
    };
    for (folder, odd, words) in cases {
        let here = init("here/web", folder).unwrap_err();
        assert_eq!(here.0, "InvalidInput", "{}", here.1);
        assert_eq!(
            here.1,
            format!("adding web refused {}: {words}", odd.display())
        );
        let there = init("there/web", folder).unwrap_err();
        assert_eq!(there, here, "the two routes answer alike");
        assert_eq!(projects(&home), SdkValue::List(Vec::new()));
    }
    let (folder, odd, _) = &cases[0];
    std::fs::remove_file(odd).unwrap();
    init("here/web", folder).unwrap_or_else(|e| panic!("project.init without the entry: {e:?}"));
    std::fs::remove_dir_all(&home).unwrap();
    for (folder, ..) in cases {
        std::fs::remove_dir_all(folder).unwrap();
    }
}

/// The home holds the Store's file: imported, the Store would hold itself.
#[test]
fn a_folder_that_holds_its_store_is_refused_and_leaves_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = home_with_box("holds-store", &listener);
    store(&home, "here");
    let init = |folder: &Path| {
        let args = init_args("here/web", folder);
        call(&home, "project.init", args, &mut |_| {})
    };
    let refused = init(&home).unwrap_err();
    assert_eq!(refused.0, "Failed", "{}", refused.1);
    let words = "the Store lies inside the folder it would import";
    assert!(refused.1.contains(words), "{}", refused.1);
    assert_eq!(projects(&home), SdkValue::List(Vec::new()));

    // The name is free for a folder beside the Store.
    let folder = tempdir("beside-store");
    std::fs::write(folder.join("README.md"), "a file\n").unwrap();
    init(&folder).unwrap_or_else(|e| panic!("project.init beside the Store: {e:?}"));
    for path in [&home, &folder] {
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[test]
fn a_special_file_is_refused_alike_on_both_routes_and_leaves_nothing() {
    const WORDS: &str =
        "a socket, FIFO or device file; Init takes regular files, directories and symbolic links";
    let mut sockets = Vec::new();
    let pipe = folder("special-pipe", "mypipe", |path| {
        nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
    });
    let socket = folder("special-socket", "s", |path| {
        sockets.push(std::os::unix::net::UnixListener::bind(path).unwrap());
    });
    refused_alike(
        "special",
        &[(pipe.0, pipe.1, WORDS), (socket.0, socket.1, WORDS)],
    );
}

#[test]
fn a_name_layerfs_cannot_store_is_refused_alike_on_both_routes_and_leaves_nothing() {
    let write = |path: &Path| std::fs::write(path, "x\n").unwrap();
    let slash = folder("name-backslash", "a\\b", write);
    let mut cases = vec![(
        slash.0,
        slash.1,
        "LayerFS cannot store a name with a backslash or one that is not UTF-8 text",
    )];
    // macOS makes this file; Linux file systems hold at most 255 bytes
    if cfg!(target_os = "macos") {
        let long = folder("name-long", &"\u{6587}".repeat(200), write);
        cases.push((
            long.0,
            long.1,
            "the name takes 600 bytes; LayerFS stores names of at most 255 bytes of UTF-8",
        ));
    }
    refused_alike("name", &cases);
}
