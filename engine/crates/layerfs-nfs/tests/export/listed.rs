//! The names a list of changes gives on an export, after the export let go of
//! a file, and after another Workspace's rename was merged in.
use crate::{client, rig};
use client::{Client, Set};
use layerfs_nfs::Server;
use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    time::Duration,
};

/// The references the export keeps: a few LOOKUPs more push one out.
const KEPT: usize = 64;

struct Case {
    rig: rig::Rig,
    at: PathBuf,
}
impl Case {
    fn new(label: &str, fill: impl FnOnce(&Path)) -> Self {
        let at = std::env::temp_dir().join(format!("layerfs-nfs-{label}-{}", std::process::id()));
        drop(fs::remove_dir_all(&at));
        let source = at.join("source");
        fs::create_dir_all(&source).unwrap();
        for file in 0..3 * KEPT {
            fs::write(source.join(format!("f{file}")), []).unwrap();
        }
        fill(&source);
        let mut rig = rig::Rig::new(&source, &at.join("work"), Duration::from_secs(60));
        rig.lookups_held = KEPT;
        Self { rig, at }
    }
    fn export(&self) -> (Server, Client, Vec<u8>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = self.rig.export(listener, 501, 20, false);
        let mut client = Client::connect(server.local_addr(), 501, 20);
        let root = client.mnt("/");
        (server, client, root)
    }
    /// Each change with its paths, and whether one may be missing.
    fn listed(&self) -> (Vec<(&'static str, Vec<String>)>, bool) {
        let operation = self.rig.bound.operation().unwrap();
        let (mut from, mut found, mut unnamed) = (None, Vec::new(), false);
        loop {
            let window = operation
                .overlay()
                .listed_changes(self.rig.bound.route(), from, 512)
                .unwrap();
            unnamed |= window.unnamed;
            if window.rows == 0 {
                return (found, unnamed);
            }
            let changes = window.changes.into_iter();
            found.extend(changes.map(|change| (change.change, change.paths)));
            from = window.next;
        }
    }
    /// Another Workspace does `act` and commits; this one, which made `own` in
    /// the root, merges that. The names it moved are answered.
    fn merge(
        &self,
        act: impl FnOnce(&mut Client, &[u8]),
        client: &mut Client,
        (root, own): (&[u8], &str),
    ) -> Vec<layerfs_overlay::Rebound> {
        client.touch(root, own.as_bytes(), 0o644).unwrap();
        let view = self.rig.view([own.len() as u8; 32]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = self.rig.serve_as(listener, &view, (501, 20), false);
        let mut other = Client::connect(server.local_addr(), 501, 20);
        let at = other.mnt("/");
        act(&mut other, &at);
        let options = layerfs_daemon::store::CommitOptions::default();
        let published = view.0.commit_captured(&options);
        published.unwrap_or_else(|failed| panic!("{:?}", failed.error));
        drop(other);
        server.stop();
        self.rig.close_view(view);
        let (shown, installed) = self.rig.commit().replaced.expect("merged");
        let mut moved = Vec::new();
        let visit = |stale: layerfs_daemon::store::Stale<'_>| {
            if let layerfs_daemon::store::Stale::Entry {
                parent,
                name,
                before,
                after,
            } = stale
            {
                moved.push(layerfs_overlay::Rebound {
                    parent,
                    name: name.as_bytes().to_vec(),
                    before,
                    after,
                });
            }
            Ok(())
        };
        let bound = &self.rig.bound;
        bound.stale_after_install(shown, installed, visit).unwrap();
        moved
    }
    fn follow(&self, moved: Vec<layerfs_overlay::Rebound>) {
        let operation = self.rig.bound.operation().unwrap();
        let route = self.rig.bound.route();
        operation
            .overlay()
            .rebind_places(route, moved, true)
            .unwrap();
    }
    fn end(self, server: Server, client: Client) {
        drop(client);
        self.rig.stop(server.stop());
        fs::remove_dir_all(&self.at).unwrap();
    }
}
fn push_out(client: &mut Client, root: &[u8]) {
    for file in 0..3 * KEPT {
        client.lookup(root, format!("f{file}").as_bytes()).unwrap();
    }
}
fn one(change: &'static str, path: &str) -> (Vec<(&'static str, Vec<String>)>, bool) {
    (vec![(change, vec![path.to_owned()])], false)
}

/// A file looked up by two names, the one of them removed and committed: when
/// it is found again by its handle, that name is not taken for its own.
#[test]
fn a_removed_name_does_not_come_back_with_a_handle() {
    let case = Case::new("listed-removed", |source| {
        fs::create_dir(source.join("other")).unwrap();
        fs::write(source.join("original"), b"text").unwrap();
        fs::hard_link(source.join("original"), source.join("other/survivor")).unwrap();
    });
    let (server, mut client, root) = case.export();
    let (other, _) = client.lookup(&root, b"other").unwrap();
    let (handle, _) = client.lookup(&other, b"survivor").unwrap();
    client.lookup(&root, b"original").unwrap();
    client.remove(&root, b"original").unwrap();
    case.rig.commit();
    push_out(&mut client, &root);
    client.lookup(&root, b"other").unwrap();
    client.write(&handle, 0, b"new").unwrap();
    assert_eq!(case.listed(), one("modified", "/other/survivor"));
    case.end(server, client);
}

#[test]
fn a_changed_symlink_has_its_name() {
    let case = Case::new("listed-symlink", |source| {
        std::os::unix::fs::symlink("target", source.join("link")).unwrap();
    });
    let (server, mut client, root) = case.export();
    let (link, _) = client.lookup(&root, b"link").unwrap();
    let time = Set {
        mtime: Some(Some((5, 0))),
        ..Set::default()
    };
    client.setattr(&link, time, None).unwrap();
    assert_eq!(case.listed(), one("modified", "/link"));
    case.end(server, client);
}

/// The client still holds the handle of a file that a merge renamed.
#[test]
fn a_name_that_a_merge_took_does_not_come_back_with_a_handle() {
    let case = Case::new("listed-merged", |source| {
        fs::write(source.join("before"), b"text").unwrap();
    });
    let (server, mut client, root) = case.export();
    let (handle, _) = client.lookup(&root, b"before").unwrap();
    let rename = |other: &mut Client, at: &[u8]| {
        other.rename(at, b"before", at, b"after").unwrap();
    };
    let moved = case.merge(rename, &mut client, (&root, "own"));
    case.follow(moved);
    push_out(&mut client, &root);
    client.write(&handle, 0, b"new").unwrap();
    // The export last saw it by a name that is gone: none is made up.
    assert_eq!(case.listed(), (Vec::new(), true));
    client.lookup(&root, b"after").unwrap();
    assert_eq!(case.listed(), one("modified", "/after"));
    case.end(server, client);
}

/// Between the install of a merge and the moment its moves were followed no
/// change has a name, and what the user moves then stays where they moved it.
#[test]
fn nothing_is_named_until_a_merge_was_followed() {
    let case = Case::new("listed-window", |source| {
        fs::create_dir(source.join("old")).unwrap();
        fs::write(source.join("old/file"), b"text").unwrap();
    });
    let (server, mut client, root) = case.export();
    let (file, _) = client.walk_to(&root, "old/file").unwrap();
    let rename = |other: &mut Client, at: &[u8]| {
        other.rename(at, b"old", at, b"new").unwrap();
    };
    let moved = case.merge(rename, &mut client, (&root, "own"));
    assert_eq!(case.listed(), (Vec::new(), false), "nothing changed yet");
    client.write(&file, 0, b"new").unwrap();
    assert_eq!(case.listed(), (Vec::new(), true), "not followed yet");
    client.rename(&root, b"new", &root, b"mine").unwrap();
    case.follow(moved);
    let (mut listed, unnamed) = case.listed();
    listed.sort();
    let expected = [
        ("added", "/mine"),
        ("modified", "/mine/file"),
        ("removed", "/new"),
    ];
    let expected = expected.map(|(change, path)| (change, vec![path.to_owned()]));
    assert_eq!((listed, unnamed), (expected.to_vec(), false));
    case.end(server, client);
}

/// Another Workspace moves a file out of a folder that it removes, and a folder
/// into one that it makes: what the Commit says of a merge leaves out the names
/// in both folders.
#[test]
fn a_name_in_a_folder_that_a_merge_made_or_removed_is_not_kept() {
    let case = Case::new("listed-folders", |source| {
        for folder in ["old", "other", "folder"] {
            fs::create_dir(source.join(folder)).unwrap();
        }
        fs::write(source.join("old/file"), b"text").unwrap();
    });
    let (server, mut client, root) = case.export();
    client.walk_to(&root, "old/file").unwrap();
    let (folder, _) = client.lookup(&root, b"folder").unwrap();
    let act = |other: &mut Client, at: &[u8]| {
        let (old, _) = other.lookup(at, b"old").unwrap();
        let (to, _) = other.lookup(at, b"other").unwrap();
        other.rename(&old, b"file", &to, b"file").unwrap();
        other.rmdir(at, b"old").unwrap();
        let made = other.mkdir(at, b"made", 0o755).unwrap().handle;
        other.rename(at, b"folder", &made, b"folder").unwrap();
    };
    let moved = case.merge(act, &mut client, (&root, "own"));
    case.follow(moved);
    client.touch(&folder, b"new", 0o644).unwrap();
    assert_eq!(case.listed(), (Vec::new(), true), "its folder is not known");
    client.walk_to(&root, "made/folder").unwrap();
    assert_eq!(case.listed(), one("added", "/made/folder/new"));
    client.remove(&folder, b"new").unwrap();
    let (file, _) = client.walk_to(&root, "other/file").unwrap();
    client.write(&file, 0, b"new").unwrap();
    assert_eq!(case.listed(), one("modified", "/other/file"));
    case.end(server, client);
}

/// A merge that could not be followed leaves no name, and the next starts anew.
#[test]
fn a_merge_that_was_not_followed_leaves_no_name_behind() {
    let case = Case::new("listed-forgotten", |source| {
        fs::write(source.join("before"), b"text").unwrap();
    });
    let (server, mut client, root) = case.export();
    let (handle, _) = client.lookup(&root, b"before").unwrap();
    let rename = |from: &'static [u8], to: &'static [u8]| {
        move |other: &mut Client, at: &[u8]| {
            other.rename(at, from, at, to).unwrap();
        }
    };
    case.merge(rename(b"before", b"middle"), &mut client, (&root, "own"));
    let operation = case.rig.bound.operation().unwrap();
    let route = case.rig.bound.route();
    operation.overlay().forget_places(route).unwrap();
    drop(operation);
    client.write(&handle, 0, b"new").unwrap();
    assert_eq!(case.listed(), (Vec::new(), true));
    client.lookup(&root, b"middle").unwrap();
    assert_eq!(case.listed(), one("modified", "/middle"));
    case.rig.commit();
    let moved = case.merge(rename(b"middle", b"after"), &mut client, (&root, "other"));
    case.follow(moved);
    client.write(&handle, 0, b"newer").unwrap();
    assert_eq!(case.listed(), one("modified", "/after"));
    case.end(server, client);
}

/// The client writes in a moved folder by its old handle and then looks it up
/// where it is, all before the merge was followed: the older place that the
/// write kept goes, also when the export lets go of the folder.
#[test]
fn a_place_kept_before_a_merge_was_followed_goes_with_it() {
    let case = Case::new("listed-before-follow", |source| {
        fs::create_dir(source.join("dir")).unwrap();
    });
    let (server, mut client, root) = case.export();
    let (dir, _) = client.lookup(&root, b"dir").unwrap();
    let act = |other: &mut Client, at: &[u8]| {
        let made = other.mkdir(at, b"made", 0o755).unwrap().handle;
        other.rename(at, b"dir", &made, b"dir").unwrap();
    };
    let moved = case.merge(act, &mut client, (&root, "own"));
    client.mkdir(&dir, b"new", 0o755).unwrap();
    client.walk_to(&root, "made/dir").unwrap();
    case.follow(moved);
    assert_eq!(case.listed(), one("added", "/made/dir/new"));
    push_out(&mut client, &root);
    assert_eq!(case.listed(), (Vec::new(), true));
    case.end(server, client);
}

/// Of two names looked up a merge removes the one seen last: a file found again
/// by its handle has the other.
#[test]
fn a_file_found_again_by_its_handle_has_the_name_that_is_left() {
    let case = Case::new("listed-other-name", |source| {
        fs::write(source.join("left"), b"text").unwrap();
        fs::hard_link(source.join("left"), source.join("removed")).unwrap();
    });
    let (server, mut client, root) = case.export();
    client.lookup(&root, b"left").unwrap();
    let (file, _) = client.lookup(&root, b"removed").unwrap();
    let act = |other: &mut Client, at: &[u8]| {
        other.remove(at, b"removed").unwrap();
    };
    let moved = case.merge(act, &mut client, (&root, "own"));
    case.follow(moved);
    push_out(&mut client, &root);
    client.write(&file, 0, b"new").unwrap();
    assert_eq!(case.listed(), one("modified", "/left"));
    case.end(server, client);
}
