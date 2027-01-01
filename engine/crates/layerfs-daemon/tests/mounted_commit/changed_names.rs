//! Real kernel mounts: the changes of a Workspace are named as its tree is
//! now, whether or not the kernel still knows its folders, and the Store is
//! asked nothing for it.
#![cfg(target_os = "linux")]
use crate::installed;
use crate::mounted::Harness;
use layerfs_protocol::daemon::{ReadyMount, Reply, Request};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_store_service::store::open::{open_store_observed, OpenedStore};
use nix::libc;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One mounted Workspace over an installed Store.
pub(crate) struct Mounted {
    fixture: installed::Fixture,
    opened: OpenedStore,
    harness: Harness,
    ready: ReadyMount,
}
impl Mounted {
    pub(crate) fn new(label: &str, build: impl FnOnce(&Path) -> usize) -> Self {
        let fixture = installed::Fixture::built(label, build);
        let opened = open_store_observed(
            fixture.config.clone(),
            installed::BINDING,
            installed::CURSOR,
            64,
            8 * 1024 * 1024,
            layerfs_storage::ReservationBlocks::default(),
        )
        .unwrap();
        let harness = Harness::new(opened.store.clone(), &fixture.directory, fixture.branch);
        let ready = harness.mount(1);
        Self {
            fixture,
            opened,
            harness,
            ready,
        }
    }
    pub(crate) fn path(&self, path: &str) -> PathBuf {
        Path::new(&self.ready.directory).join(path)
    }
    /// Drops the names, inodes and pages the kernel holds of this mount: it
    /// forgets every folder it looked up.
    pub(crate) fn forget(&self) {
        let target = std::ffi::CString::new(self.ready.directory.as_str()).unwrap();
        let flags = libc::MS_REMOUNT | libc::MS_NOSUID | libc::MS_NODEV;
        let null = std::ptr::null();
        // SAFETY: the target is a live string; a remount reads no other pointer.
        let done = unsafe { libc::mount(null, target.as_ptr(), null, flags, null.cast()) };
        assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
        crate::mounted::until("the kernel's names are forgotten", || {
            let held = self.harness.engine_resources(self.ready.token);
            held.open.kernel_entries <= 1
        });
    }
    /// One answer: its entries as (path, change, type), whether it is
    /// partial, and where the next page starts.
    #[allow(clippy::type_complexity)]
    pub(crate) fn answer(
        &self,
        under: Option<&str>,
        page: Option<(i64, Option<String>)>,
    ) -> (Vec<(String, String, String)>, bool, Option<String>) {
        let (limit, after) = page.unzip();
        let args = SdkValue::map([
            ("path", SdkValue::text(&self.ready.directory)),
            ("under", SdkValue::opt_text(under.map(str::to_owned))),
            ("limit", limit.map_or(SdkValue::Null, SdkValue::Int)),
            ("after", SdkValue::opt_text(after.flatten())),
        ]);
        let read = self.read_bytes();
        let answer = match (self.harness.service)
            .execute_control(&Request::Sdk(SdkCall {
                method: "backend.daemon.workspace.list_changed".into(),
                args,
            }))
            .unwrap()
            .reply
        {
            Reply::Sdk(answer) => answer,
            other => panic!("{other:?}"),
        };
        assert_eq!(self.read_bytes(), read, "the Store was read");
        let Some(SdkValue::List(entries)) = answer.get("entries") else {
            panic!("{answer:?}");
        };
        let field = |entry: &SdkValue, name| entry.get_text(name).unwrap().to_owned();
        let entries = (entries.iter())
            .map(|entry| {
                (
                    field(entry, "path"),
                    field(entry, "change"),
                    field(entry, "type"),
                )
            })
            .collect();
        let partial = answer.get("partial") == Some(&SdkValue::Bool(true));
        (entries, partial, answer.get_text("next").map(str::to_owned))
    }
    /// Every entry in pages of `limit` rows, in path order, and whether a page
    /// says that it lacks one.
    pub(crate) fn paged(&self, limit: i64) -> (Vec<(String, String, String)>, bool) {
        let (mut all, mut after, mut lacks) = (Vec::new(), None, false);
        loop {
            let (entries, partial, next) = self.answer(None, Some((limit, after)));
            lacks |= partial;
            all.extend(entries);
            let Some(next) = next else { break };
            after = Some(next);
        }
        all.sort();
        (all, lacks)
    }
    /// The same of a whole list.
    pub(crate) fn pages(&self, limit: i64) -> Vec<(String, String, String)> {
        let (all, lacks) = self.paged(limit);
        assert!(!lacks, "{all:?}");
        all
    }
    /// The whole list is `expected`: in one read, in pages of any size, and
    /// again when the kernel has forgotten the folders.
    pub(crate) fn lists(&self, expected: &[(&str, &str, &str)]) {
        let mut expected: Vec<_> = (expected.iter())
            .map(|(path, change, kind)| {
                ((*path).to_owned(), (*change).to_owned(), (*kind).to_owned())
            })
            .collect();
        expected.sort();
        for forgotten in [false, true] {
            if forgotten {
                self.forget();
            }
            let (mut entries, partial, next) = self.answer(None, None);
            entries.sort();
            assert_eq!(entries, expected, "forgotten: {forgotten}");
            assert!(!partial && next.is_none());
            for limit in [1, 2, 5] {
                assert_eq!(self.pages(limit), expected, "in pages of {limit}");
            }
        }
    }
    /// The bytes that the Store's read sessions have returned so far.
    fn read_bytes(&self) -> u64 {
        let sessions = self.opened.diagnostics().unwrap().readers;
        sessions.iter().map(|session| session.returned_bytes).sum()
    }
    /// The changed rows that windows have read so far, and those there are.
    pub(crate) fn changed_rows(&self) -> (u64, u64) {
        let operation = self.operation();
        let state = (operation.overlay().state(operation.workspace().route())).unwrap();
        let sql = operation.overlay().diagnostics().unwrap().sql_foreground;
        let read = sql.statements[layerfs_overlay::StatementKind::Capture as usize].rows_returned;
        (read, state.dirty_directory_entries + state.dirty_inodes)
    }
    pub(crate) fn operation(&self) -> layerfs_daemon::store::StoreOperation {
        self.harness.service.operation(self.ready.token).unwrap()
    }
    pub(crate) fn commit(&self) {
        self.harness.try_commit(self.ready.token).unwrap();
        self.lists(&[]);
    }
    pub(crate) fn end(self) {
        self.harness.unmount(&self.ready);
        self.close();
    }
    fn close(self) {
        self.harness.stop();
        drop(self.opened);
        self.fixture.cleanup();
    }
}

fn append(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    bytes.extend_from_slice(b"changed\n");
    fs::write(path, bytes).unwrap();
}

/// A changed file loses a name: it is listed by one it still has, of those
/// that were looked up. One that never was is not made up.
#[test]
fn a_changed_file_is_named_by_a_name_it_still_has() {
    let mounted = Mounted::new("named-links", |source| {
        fs::create_dir_all(source.join("far/away")).unwrap();
        fs::write(source.join("near"), b"one file\n").unwrap();
        fs::hard_link(source.join("near"), source.join("far/away/name")).unwrap();
        fs::hard_link(source.join("near"), source.join("far/other")).unwrap();
        5
    });
    append(&mounted.path("near"));
    mounted.lists(&[("/near", "modified", "file")]);
    for name in ["far/other", "far/away/name"] {
        fs::metadata(mounted.path(name)).unwrap();
    }
    fs::remove_file(mounted.path("near")).unwrap();
    mounted.lists(&[
        ("/far/other", "modified", "file"),
        ("/near", "removed", "file"),
    ]);
    fs::remove_file(mounted.path("far/other")).unwrap();
    mounted.lists(&[
        ("/far/away/name", "modified", "file"),
        ("/far/other", "removed", "file"),
        ("/near", "removed", "file"),
    ]);
    mounted.commit();
    append(&mounted.path("far/away/name"));
    mounted.lists(&[("/far/away/name", "modified", "file")]);
    fs::hard_link(mounted.path("far/away/name"), mounted.path("unseen")).unwrap();
    mounted.commit();
    mounted.forget();
    append(&mounted.path("far/away/name"));
    fs::remove_file(mounted.path("far/away/name")).unwrap();
    let gone = |path: &str| (path.to_owned(), "removed".to_owned(), "file".to_owned());
    let (entries, partial, _) = mounted.answer(None, None);
    assert_eq!(
        (entries, partial),
        (vec![gone("/far/away/name")], true),
        "the changed file has a name that nobody asked for"
    );
    fs::metadata(mounted.path("unseen")).unwrap();
    let (entries, partial, _) = mounted.answer(None, None);
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(!partial);
    mounted.end();
}

/// A changed file may have a name in the folder asked for that nobody looked up:
/// the answer says that it can lack one.
#[test]
fn a_link_nobody_looked_up_is_not_left_out_silently() {
    let mounted = Mounted::new("named-scope", |source| {
        for folder in ["one", "two"] {
            fs::create_dir(source.join(folder)).unwrap();
        }
        fs::write(source.join("one/file"), b"one file\n").unwrap();
        fs::hard_link(source.join("one/file"), source.join("two/file")).unwrap();
        4
    });
    append(&mounted.path("one/file"));
    let at = |path: &str| (path.to_owned(), "modified".to_owned(), "file".to_owned());
    let under = |folder| {
        let (entries, partial, _) = mounted.answer(Some(folder), None);
        (entries, partial)
    };
    assert_eq!(under("/one"), (vec![at("/one/file")], false));
    assert_eq!(under("/two"), (vec![], true));
    fs::metadata(mounted.path("two/file")).unwrap();
    assert_eq!(under("/two"), (vec![at("/two/file")], false));
    mounted.end();
}

/// What changed below a folder that was renamed is listed where it is now.
#[test]
fn changes_below_a_renamed_folder_are_named_where_they_are() {
    let mounted = Mounted::new("named-renamed", |source| {
        fs::create_dir_all(source.join("old/sub/deep")).unwrap();
        fs::create_dir_all(source.join("place")).unwrap();
        for file in ["old/sub/deep/edited", "old/sub/deep/gone", "old/sub/kept"] {
            fs::write(source.join(file), b"text\n").unwrap();
        }
        7
    });
    fs::rename(mounted.path("old"), mounted.path("place/new")).unwrap();
    append(&mounted.path("place/new/sub/deep/edited"));
    fs::remove_file(mounted.path("place/new/sub/deep/gone")).unwrap();
    fs::write(mounted.path("place/new/sub/made"), b"new\n").unwrap();
    for folder in ["place/new", "place/new/sub/deep"] {
        let mode = fs::Permissions::from_mode(0o700);
        fs::set_permissions(mounted.path(folder), mode).unwrap();
    }
    let moved = [
        ("/old", "removed", "dir"),
        ("/place/new", "added", "dir"),
        ("/place/new/sub/deep", "modified", "dir"),
        ("/place/new/sub/deep/edited", "modified", "file"),
        ("/place/new/sub/deep/gone", "removed", "file"),
        ("/place/new/sub/made", "added", "file"),
    ];
    mounted.lists(&moved);
    let (below, partial, _) = mounted.answer(Some("/place/new/sub/deep"), None);
    let below: Vec<_> = below.iter().map(|(path, ..)| path.as_str()).collect();
    assert_eq!(below, [moved[2].0, moved[3].0, moved[4].0]);
    assert!(!partial);
    mounted.commit();
    append(&mounted.path("place/new/sub/deep/edited"));
    mounted.lists(&[("/place/new/sub/deep/edited", "modified", "file")]);
    mounted.end();
}

/// A file in the last of many folders is named.
#[test]
fn a_change_is_named_in_a_tree_of_more_than_4096_folders() {
    let folders = 4_300;
    let mounted = Mounted::new("named-many", |source| {
        for folder in 0..folders {
            fs::create_dir(source.join(format!("folder-{folder:04}"))).unwrap();
        }
        let last = source.join(format!("folder-{:04}/below", folders - 1));
        fs::create_dir(&last).unwrap();
        fs::write(last.join("file"), b"text\n").unwrap();
        fs::write(last.join("gone"), b"text\n").unwrap();
        folders + 3
    });
    let below = format!("/folder-{:04}/below", folders - 1);
    append(&mounted.path(&format!("{}/file", &below[1..])));
    fs::remove_file(mounted.path(&format!("{}/gone", &below[1..]))).unwrap();
    let expected = [
        (format!("{below}/file"), "modified"),
        (format!("{below}/gone"), "removed"),
    ];
    let expected = expected
        .each_ref()
        .map(|(path, change)| (path.as_str(), *change, "file"));
    mounted.lists(&expected);
    mounted.end();
}

/// A base file changed and then removed is one entry, on whichever page.
#[test]
fn a_file_changed_and_removed_is_listed_once() {
    let mounted = Mounted::new("named-once", |source| {
        fs::create_dir(source.join("docs")).unwrap();
        for file in 0..6 {
            fs::write(source.join(format!("docs/{file}")), b"text\n").unwrap();
        }
        7
    });
    for file in 0..5 {
        append(&mounted.path(&format!("docs/{file}")));
    }
    for file in 0..4 {
        fs::remove_file(mounted.path(&format!("docs/{file}"))).unwrap();
    }
    mounted.lists(&[
        ("/docs/0", "removed", "file"),
        ("/docs/1", "removed", "file"),
        ("/docs/2", "removed", "file"),
        ("/docs/3", "removed", "file"),
        ("/docs/4", "modified", "file"),
    ]);
    mounted.end();
}

/// A name that binds what it did in the base is no change, whatever its file
/// or folder went through on the way.
#[test]
fn a_name_taken_away_and_given_back_is_no_change() {
    let mounted = Mounted::new("named-back", |source| {
        fs::create_dir_all(source.join("folder/below")).unwrap();
        fs::write(source.join("folder/below/file"), b"text\n").unwrap();
        fs::write(source.join("file"), b"text\n").unwrap();
        4
    });
    for name in ["file", "folder"] {
        fs::rename(mounted.path(name), mounted.path("aside")).unwrap();
        fs::rename(mounted.path("aside"), mounted.path(name)).unwrap();
    }
    mounted.lists(&[]);
    append(&mounted.path("folder/below/file"));
    append(&mounted.path("file"));
    let mode = fs::Permissions::from_mode(0o700);
    fs::set_permissions(mounted.path("folder"), mode).unwrap();
    mounted.lists(&[
        ("/file", "modified", "file"),
        ("/folder", "modified", "dir"),
        ("/folder/below/file", "modified", "file"),
    ]);
    mounted.end();
}

/// While a Commit runs, its changes are not saved yet: they are listed, with
/// those made since, and so they are until a failed one's rows are folded
/// back.
#[test]
fn the_changes_of_a_running_commit_are_listed() {
    let mounted = Mounted::new("named-running", |source| {
        fs::create_dir_all(source.join("docs/below")).unwrap();
        for file in ["docs/a", "docs/b", "docs/c", "docs/below/d"] {
            fs::write(source.join(file), b"text\n").unwrap();
        }
        6
    });
    append(&mounted.path("docs/a"));
    fs::remove_file(mounted.path("docs/b")).unwrap();
    fs::write(mounted.path("docs/new"), b"new\n").unwrap();
    fs::write(mounted.path("docs/short"), b"new\n").unwrap();
    fs::rename(mounted.path("docs/below"), mounted.path("moved")).unwrap();
    let operation = mounted.operation();
    let route = operation.workspace().route();
    let capture = operation.overlay().capture(route).unwrap();
    let sealed = [
        ("/docs/a", "modified", "file"),
        ("/docs/b", "removed", "file"),
        ("/docs/below", "removed", "dir"),
        ("/docs/new", "added", "file"),
        ("/docs/short", "added", "file"),
        ("/moved", "added", "dir"),
    ];
    mounted.lists(&sealed);
    // Changes above the sealed ones: to a file of the base, to one made
    // before, a new name of the base removed again, and a second rename.
    append(&mounted.path("docs/c"));
    append(&mounted.path("moved/d"));
    append(&mounted.path("docs/new"));
    fs::remove_file(mounted.path("docs/short")).unwrap();
    fs::write(mounted.path("docs/b"), b"again\n").unwrap();
    fs::rename(mounted.path("moved"), mounted.path("docs/twice")).unwrap();
    let all = [
        ("/docs/a", "modified", "file"),
        ("/docs/b", "modified", "file"),
        ("/docs/below", "removed", "dir"),
        ("/docs/c", "modified", "file"),
        ("/docs/new", "added", "file"),
        ("/docs/twice", "added", "dir"),
        ("/docs/twice/d", "modified", "file"),
    ];
    mounted.lists(&all);
    operation.overlay().resolve_failed(route, capture).unwrap();
    mounted.lists(&all);
    drop(operation);
    mounted.commit();
    mounted.end();
}

/// The changed paths include edited and removed descendants of a renamed tree.
#[test]
fn a_renamed_tree_lists_changed_descendants() {
    let mounted = Mounted::new("named-refused", |source| {
        fs::create_dir_all(source.join("old/sub")).unwrap();
        for file in ["old/sub/edited", "old/sub/gone", "linked"] {
            fs::write(source.join(file), b"text\n").unwrap();
        }
        fs::hard_link(source.join("linked"), source.join("old/other")).unwrap();
        6
    });
    fs::rename(mounted.path("old"), mounted.path("new")).unwrap();
    append(&mounted.path("new/sub/edited"));
    append(&mounted.path("linked"));
    fs::metadata(mounted.path("new/other")).unwrap();
    for gone in ["linked", "new/sub/gone"] {
        fs::remove_file(mounted.path(gone)).unwrap();
    }
    let changed = [
        "/linked",
        "/new",
        "/new/other",
        "/new/sub/edited",
        "/new/sub/gone",
        "/old",
    ];
    let mut paths: Vec<_> = mounted.pages(2).into_iter().map(|e| e.0).collect();
    paths.sort();
    assert_eq!(paths, changed);
    mounted.commit();
    fs::rename(mounted.path("new"), mounted.path("aside")).unwrap();
    fs::rename(mounted.path("aside"), mounted.path("new")).unwrap();
    mounted.lists(&[]);
    mounted.end();
}

/// Trees that were unpacked aside and moved to their place, and that the kernel
/// has forgotten: one call reads the rows it lists and the folders above them.
#[test]
fn a_forgotten_new_tree_is_listed_where_it_is() {
    let mounted = Mounted::new("named-forgotten", |source| {
        fs::write(source.join("one"), b"text\n").unwrap();
        1
    });
    let mut folders = Vec::new();
    for package in 0..40 {
        let mut folder = mounted.path(&format!("stage/{package}"));
        for name in ["", "a", "b", "c", "d", "e", "f", "g"] {
            folder.push(name);
            fs::create_dir_all(&folder).unwrap();
            for file in 0..5 {
                fs::write(folder.join(format!("{file}")), b"").unwrap();
            }
        }
        folders.push(folder);
    }
    for package in 0..40 {
        let place = mounted.path(&format!("place/{package}"));
        fs::create_dir_all(&place).unwrap();
        fs::rename(mounted.path(&format!("stage/{package}")), place.join("in")).unwrap();
    }
    mounted.forget();
    let (before, all) = mounted.changed_rows();
    let (entries, partial, _) = mounted.answer(None, None);
    let (listed, _) = mounted.changed_rows();
    assert!(partial && entries.len() > 200, "{}", entries.len());
    println!("{all} changed: listed with {}", listed - before);
    for (path, ..) in &entries {
        assert!(
            mounted.path(path.trim_start_matches('/')).exists(),
            "{path}"
        );
    }
    assert!(listed - before < all);
    mounted.commit();
    mounted.end();
}
