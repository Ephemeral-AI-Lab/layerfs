//! The files and folders a merge removes, as the Commit tells the kernel
//! before its install (`announce_removed`): an open by a path the kernel still
//! knows must look it up again, or it opens a file that is gone. The kernel is
//! a mount of the engine and the notifications go to a record.
use crate::live;
use crate::support;

use layerfs_content::filesystem::PathName;
use layerfs_history::CommitOutcome;
use layerfs_overlay::KernelMount;
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitSuccess, KernelNotices, Stale,
};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_vfs::{KernelReadDecision, KernelReadOperation, VisitFacts};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::{Arc, Mutex, Once},
};
use support::{Change, Fixture};

const NAMES: [&str; 4] = ["first", "folder", "second", "stays"];

fn tmp() {
    static SET: Once = Once::new();
    SET.call_once(|| std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR")));
}
fn base(source: &std::path::Path) -> usize {
    for name in ["first", "second", "stays"] {
        std::fs::write(source.join(name), name.as_bytes()).unwrap();
    }
    std::fs::create_dir(source.join("folder")).unwrap();
    4
}
fn options() -> CommitOptions {
    CommitOptions {
        caller: None,
        force: false,
        message: Some("removed files".into()),
        expected: None,
        writeback: false,
    }
}

/// What the kernel was told, in order.
#[derive(Default)]
struct Told(Mutex<Vec<String>>);
impl Told {
    fn push(&self, told: String) -> std::io::Result<()> {
        self.0.lock().unwrap().push(told);
        Ok(())
    }
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}
impl KernelNotices for Told {
    fn entry(&self, parent: u64, name: &[u8]) -> std::io::Result<()> {
        let name = String::from_utf8_lossy(name);
        self.push(format!("the file of {name} in {parent}"))
    }
    fn expire(&self, parent: u64, name: &[u8]) -> std::io::Result<()> {
        let name = String::from_utf8_lossy(name);
        self.push(format!("the name {name} in {parent}"))
    }
    fn answered(&self, folder: u64) -> std::io::Result<()> {
        self.push(format!("wait for answers in {folder}"))
    }
    fn attributes(&self, serial: u64) -> std::io::Result<()> {
        self.push(format!("the attributes of {serial}"))
    }
}

/// One Workspace with a kernel mount that looked up every file of the base.
struct Scene {
    fixture: Fixture,
    workspace: BoundWorkspace,
    mount: KernelMount,
    serials: BTreeMap<&'static str, u64>,
    told: Arc<Told>,
}
impl Scene {
    fn new(label: &str, id: u8) -> Rc<Self> {
        Self::prepared(label, id, &[])
    }
    fn prepared(label: &str, id: u8, initial: &[Change<'_>]) -> Rc<Self> {
        tmp();
        let fixture = Fixture::new(label, base);
        fixture.fork("lane");
        if !initial.is_empty() {
            fixture.workspace_commit("lane", initial, id - 1, || {});
        }
        let workspace = live::bind(&fixture, id, "lane");
        let mount = {
            let operation = workspace.operation().unwrap();
            let route = operation.workspace().route();
            operation.overlay().kernel_mount(route, 1).unwrap()
        };
        let mut scene = Self {
            fixture,
            workspace,
            mount,
            serials: BTreeMap::new(),
            told: Arc::default(),
        };
        for name in NAMES {
            let (serial, outgoing) = scene.asked(name, None).unwrap();
            assert!(!outgoing, "{name} before any merge");
            scene.serials.insert(name, serial);
        }
        Rc::new(scene)
    }
    /// A LOOKUP of `name`, or a GETATTR of the file it had: the inode, and
    /// whether the answer said that it goes.
    fn asked(&self, name: &str, serial: Option<u64>) -> Option<(u64, bool)> {
        self.asked_in(self.mount.root_serial(), name, serial)
    }
    fn asked_in(&self, root: u64, name: &str, serial: Option<u64>) -> Option<(u64, bool)> {
        let operation = self.workspace.operation().unwrap();
        let mut facts = Arc::new(VisitFacts::default());
        loop {
            let asked = match serial {
                Some(serial) => KernelReadOperation::Getattr { serial },
                None => KernelReadOperation::Lookup {
                    parent: root,
                    name: PathName::new(name).unwrap(),
                },
            };
            let visit = operation
                .workspace()
                .kernel_read_visit(
                    operation.resident(),
                    self.mount,
                    serial.unwrap_or(root),
                    None,
                    asked,
                    facts.clone(),
                )
                .unwrap();
            let seen = operation
                .overlay()
                .kernel_observe_visit(operation.workspace().route(), Box::new(visit))
                .unwrap();
            if serial.is_none() {
                seen.result
                    .as_ref()
                    .expect("LOOKUP must acquire its reference");
            }
            match &seen.decision {
                Some(KernelReadDecision::Value(found)) => {
                    return Some((found.inode.serial, found.outgoing))
                }
                Some(KernelReadDecision::Needs(needs)) => Arc::make_mut(&mut facts)
                    .supply(&operation.workspace().base().unwrap(), needs, None)
                    .unwrap(),
                _ => return None,
            }
        }
    }
    /// Whether a GETATTR of each file and folder of the base is answered, and
    /// says that it goes.
    fn going(&self) -> Vec<(&'static str, Option<bool>)> {
        let asked = |(name, serial): (&&'static str, &u64)| {
            let answer = self.asked(name, Some(*serial));
            (*name, answer.map(|(_, outgoing)| outgoing))
        };
        self.serials.iter().map(asked).collect()
    }
    /// Another Workspace's Commit.
    fn elsewhere(&self, id: u8, changes: &[Change<'_>]) {
        self.fixture.workspace_commit("lane", changes, id, || {});
    }
    /// Commits with the record in place; `during` runs at each phase boundary
    /// of this Commit, not of one that it makes itself.
    fn commit(
        &self,
        during: impl Fn(&'static str, bool) + 'static,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        self.commit_telling(self.told.clone(), during)
    }
    fn commit_telling(
        &self,
        notices: Arc<dyn KernelNotices>,
        during: impl Fn(&'static str, bool) + 'static,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        let recording = Recording::start();
        let inside = Cell::new(false);
        mark_phases(Some(Box::new(move |name, end| {
            if !inside.replace(true) {
                during(name, end);
                inside.set(false);
            }
        })));
        let result = self
            .workspace
            .with_kernel_notices(Some(notices), || self.workspace.commit_captured(&options()));
        mark_phases(None);
        drop(recording);
        result
    }
    fn end(self: Rc<Self>) {
        let scene = Rc::into_inner(self).unwrap();
        let operation = scene.workspace.operation().unwrap();
        let route = operation.workspace().route();
        operation
            .overlay()
            .kernel_revoke(route, scene.mount)
            .unwrap();
        drop(operation);
        scene.workspace.close().unwrap();
        scene.fixture.cleanup();
    }
}
fn published(committed: &CommitSuccess) -> bool {
    matches!(committed.history, Some(CommitOutcome::Committed { .. }))
}

/// Between the notice and the install, every answer about the removed file
/// says so, those about the others do not. After it the file is gone and
/// nothing is marked. A Commit that merges nothing tells the kernel nothing.
#[test]
fn a_removed_file_is_announced_before_the_install() {
    let scene = Scene::new("removed-announced", 71);
    let changes = [
        Change::SaveOver("/first", b"replaced\n"),
        Change::Rmdir("/folder"),
    ];
    scene.elsewhere(72, &changes);
    live::change(&scene.workspace, &[Change::Create("/own", b"own\n")]);
    let seen: Rc<RefCell<Vec<_>>> = Rc::default();
    let (during, into) = (scene.clone(), seen.clone());
    let committed = scene.commit(move |name, end| {
        if matches!((name, end), ("live.early", false) | ("install", _)) {
            let asked = |name| during.asked(name, None).map(|(_, outgoing)| outgoing);
            let found = ["first", "folder"].map(asked);
            into.borrow_mut()
                .push((name, end, during.going(), found, during.told.take()));
        }
    });
    assert!(published(&committed.unwrap_or_else(|f| panic!("{f:?}"))));
    let (folder, root) = (scene.serials["folder"], scene.mount.root_serial());
    let stay = [("second", Some(false)), ("stays", Some(false))];
    let going = |goes| [[("first", goes), ("folder", goes)], stay].concat();
    let told = vec![
        format!("wait for answers in {root}"),
        format!("the attributes of {folder}"),
        format!("the name first in {root}"),
        format!("the name folder in {root}"),
    ];
    assert_eq!(
        *seen.borrow(),
        [
            (
                "live.early",
                false,
                going(Some(false)),
                [Some(false); 2],
                vec![]
            ),
            ("install", false, going(Some(true)), [Some(true); 2], told),
            // The name has the new file now.
            ("install", true, going(None), [Some(false), None], vec![]),
        ]
    );
    live::change(&scene.workspace, &[Change::Unlink("/stays")]);
    let committed = scene.commit(|_, _| {}).unwrap_or_else(|f| panic!("{f:?}"));
    assert!(published(&committed) && committed.merge.is_none());
    assert!(scene.told.take().is_empty());
    scene.end();
}

/// The install walk includes replacements as well as additions and removals.
/// Workspace status needs both serials to follow a changed binding.
#[test]
fn the_install_walk_preserves_both_sides_of_a_replacement() {
    let scene = Scene::new("removed-names", 82);
    let changes = [
        Change::SaveOver("/first", b"replaced\n"),
        Change::Rmdir("/folder"),
        Change::Create("/new", b"new\n"),
    ];
    scene.elsewhere(83, &changes);
    live::change(&scene.workspace, &[Change::Create("/own", b"own\n")]);
    let between = |changes: &'static [Change<'static>]| {
        let during = scene.clone();
        scene.commit(move |name, end| {
            if (name, end) == ("live.removed", true) {
                live::change(&during.workspace, changes);
            }
        })
    };
    let refused = between(&[
        Change::Rename("/first", "/kept"),
        Change::Create("/first", b"mine\n"),
    ]);
    let refused = refused.unwrap_err();
    assert!(refused.published.is_none());
    assert!(
        matches!(refused.error, CommitError::LiveConflict { .. }),
        "{refused:?}"
    );
    // Back to where the program was.
    let back = [Change::Unlink("/first"), Change::Rename("/kept", "/first")];
    live::change(&scene.workspace, &back);

    let committed = between(&[Change::Write("/stays", b"later\n")]);
    let committed = committed.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(published(&committed));
    let (shown, installed) = committed.replaced.expect("a merged root");
    let mut names = Vec::new();
    scene
        .workspace
        .stale_after_install(shown, installed, |stale| {
            if let Stale::Entry {
                parent,
                name,
                before,
                after,
            } = stale
            {
                assert_eq!(parent, scene.mount.root_serial());
                assert_ne!(before, after);
                names.push((name.to_owned(), before.is_some(), after.is_some()));
            }
            Ok(())
        })
        .unwrap();
    names.sort();
    assert_eq!(
        names,
        [
            ("first".into(), true, true),
            ("folder".into(), true, false),
            ("new".into(), false, true)
        ]
    );
    scene.end();
}

/// A name that a merge takes from a file that stays is ended before the
/// install as well, and told after it. The file is not marked.
#[test]
fn a_moved_name_is_ended_before_the_install() {
    let scene = Scene::new("removed-moved", 84);
    scene.elsewhere(85, &[Change::Rename("/second", "/moved")]);
    live::change(&scene.workspace, &[Change::Create("/own", b"own\n")]);
    let seen: Rc<RefCell<Vec<_>>> = Rc::default();
    let (during, into) = (scene.clone(), seen.clone());
    let committed = scene.commit(move |name, end| {
        if (name, end) == ("install", false) {
            into.borrow_mut().push((during.going(), during.told.take()));
        }
    });
    let committed = committed.unwrap_or_else(|failure| panic!("{failure:?}"));
    let root = scene.mount.root_serial();
    let ordinary = NAMES.map(|name| (name, Some(false))).to_vec();
    let told = vec![format!("the name second in {root}")];
    assert_eq!(*seen.borrow(), [(ordinary, told)]);
    let (shown, installed) = committed.replaced.unwrap();
    let mut moved = None;
    let mut second = None;
    scene
        .workspace
        .stale_after_install(shown, installed, |stale| {
            match stale {
                Stale::Entry {
                    name: "moved",
                    after,
                    ..
                } => moved = after,
                Stale::Entry {
                    name: "second",
                    before,
                    ..
                } => second = before,
                _ => {}
            }
            Ok(())
        })
        .unwrap();
    assert!(moved.is_some());
    assert_eq!(moved, second);
    scene.end();
}

/// A program changes the file while the Commit takes the lane: the Commit is
/// refused. What it announced stays so, since the kernel has names of it that
/// it looks up without the folder's lock, until the next Commit installs.
#[test]
fn a_refused_commit_leaves_its_mark_until_the_next_install() {
    let scene = Scene::new("removed-refused", 80);
    let changes = [Change::Unlink("/first"), Change::Rmdir("/folder")];
    scene.elsewhere(81, &changes);
    live::change(&scene.workspace, &[Change::Create("/own", b"own\n")]);
    let seen: Rc<RefCell<Vec<_>>> = Rc::default();
    let (during, into) = (scene.clone(), seen.clone());
    let refused = scene.commit(move |name, end| {
        if (name, end) == ("lane", false) {
            into.borrow_mut().push(during.going());
            live::change(&during.workspace, &[Change::Mode("/first", 0o600)]);
        }
    });
    let refused = refused.unwrap_err();
    assert!(refused.published.is_none());
    let CommitError::LiveConflict { paths } = &refused.error else {
        panic!("{refused:?}")
    };
    assert_eq!(*paths, ["/first"]);
    let marked = |goes| {
        let stay = [("second", Some(false)), ("stays", Some(false))];
        [[("first", goes), ("folder", goes)], stay].concat()
    };
    assert_eq!(*seen.borrow(), [marked(Some(true))]);
    assert_eq!(scene.going(), marked(Some(true)));
    let committed = scene.commit(|_, _| {}).unwrap_or_else(|f| panic!("{f:?}"));
    assert!(published(&committed));
    assert_eq!(scene.going(), marked(None));
    scene.end();
}

/// The head moves once more as the lane is taken, and the second change
/// removes another file the kernel knows: it is announced as well, without
/// the lane, and the Commit publishes.
#[test]
fn a_file_removed_by_the_in_lane_step_is_announced_without_the_lane() {
    let scene = Scene::new("removed-in-lane", 73);
    scene.elsewhere(74, &[Change::Unlink("/first")]);
    live::change(&scene.workspace, &[Change::Create("/own", b"own\n")]);
    let seen: Rc<RefCell<Vec<_>>> = Rc::default();
    let (during, into) = (scene.clone(), seen.clone());
    let committed = scene.commit(move |name, end| match (name, end) {
        ("lane", false) => during.elsewhere(75, &[Change::Unlink("/second")]),
        ("live.removed.lane", false) | ("install", false) => {
            into.borrow_mut().push((during.going(), during.told.take()))
        }
        _ => {}
    });
    let committed = committed.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(published(&committed));
    assert!(committed.merge.unwrap().lane_paths.is_some());
    let root = scene.mount.root_serial();
    let told = |name| vec![format!("the name {name} in {root}")];
    let going = |second| {
        let goes = [("first", Some(true)), ("folder", Some(false))];
        [goes, [("second", Some(second)), ("stays", Some(false))]].concat()
    };
    // The step walks every name again, so the first is told once more.
    let both = [told("first"), told("second")].concat();
    let expected = [(going(false), told("first")), (going(true), both)];
    assert_eq!(*seen.borrow(), expected);
    scene.end();
}

/// The head moves a third time while the lane is not held: the Commit is
/// refused with the file's path and publishes nothing. The next one takes
/// everything in.
#[test]
fn a_head_that_moves_while_the_lane_is_released_refuses_the_commit() {
    thread_local! {
        static SCENE: RefCell<Option<Rc<Scene>>> = const { RefCell::new(None) };
    }
    /// Publishes another Commit when the kernel is told about the second
    /// file, on the thread of the Commit that tells it.
    struct Moving;
    impl KernelNotices for Moving {
        fn entry(&self, _parent: u64, _name: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
        fn expire(&self, _parent: u64, name: &[u8]) -> std::io::Result<()> {
            if name == b"second" {
                let scene = SCENE.take().expect("told once");
                scene.elsewhere(78, &[Change::Create("/third", b"3\n")]);
            }
            Ok(())
        }
        fn answered(&self, _folder: u64) -> std::io::Result<()> {
            Ok(())
        }
        fn attributes(&self, _serial: u64) -> std::io::Result<()> {
            Ok(())
        }
    }
    let scene = Scene::new("removed-moved-again", 76);
    scene.elsewhere(77, &[Change::Unlink("/first")]);
    live::change(&scene.workspace, &[Change::Create("/own", b"own\n")]);
    SCENE.set(Some(scene.clone()));
    let during = scene.clone();
    let refused = scene.commit_telling(Arc::new(Moving), move |name, end| {
        if (name, end) == ("lane", false) {
            during.elsewhere(79, &[Change::Unlink("/second")]);
        }
    });
    let refused = refused.unwrap_err();
    assert!(refused.published.is_none());
    let CommitError::LiveConflict { paths } = &refused.error else {
        panic!("{refused:?}")
    };
    assert_eq!(*paths, ["/second"]);
    let marked = NAMES.map(|name| (name, Some(["first", "second"].contains(&name))));
    assert_eq!(scene.going(), marked);

    let committed = scene.commit(|_, _| {}).unwrap_or_else(|f| panic!("{f:?}"));
    assert!(published(&committed));
    for (path, text) in [
        ("/own", Some("own\n")),
        ("/third", Some("3\n")),
        ("/second", None),
    ] {
        let held = live::committed(&scene.fixture, "lane", path);
        assert_eq!(held.as_deref(), text, "{path}");
    }
    scene.end();
}

/// A merge can restore a serial whose last name we unlinked locally.
#[test]
fn a_merge_must_not_bind_a_name_to_a_held_orphan() {
    let scene = Scene::new("orphan-merge", 91);
    scene.elsewhere(92, &[Change::Link("/first", "/alias")]);
    live::change(&scene.workspace, &[Change::Unlink("/first")]);
    let failed = scene.commit(|_, _| {}).unwrap_err();
    assert!(failed.published.is_none());
    assert!(
        matches!(&failed.error, CommitError::LiveConflict { paths } if paths == &["/alias"]),
        "{failed:?}"
    );
    assert_eq!(scene.asked("alias", None), None);
    let serial = scene.serials["first"];
    let operation = scene.workspace.operation().unwrap();
    operation
        .overlay()
        .kernel_forget_owner(operation.workspace().route(), scene.mount, serial, 1, None)
        .unwrap();
    drop(operation);
    let committed = scene
        .commit(|_, _| {})
        .unwrap_or_else(|failed| panic!("{failed:?}"));
    assert!(published(&committed));
    assert_eq!(scene.asked("alias", None), Some((serial, false)));
    scene.end();
}

#[test]
fn a_second_merge_removes_both_names_of_a_kernel_referenced_alias() {
    let scene = Scene::prepared(
        "alias-in-lane",
        84,
        &[Change::Link("/second", "/folder/alias")],
    );
    let file = scene.serials["second"];
    let folder = scene.serials["folder"];
    assert_eq!(scene.asked_in(folder, "alias", None), Some((file, false)));
    scene.elsewhere(85, &[Change::Unlink("/first")]);
    live::change(&scene.workspace, &[Change::Create("/own", b"mine")]);
    let during = scene.clone();
    let result = scene.commit(move |phase, end| {
        if (phase, end) == ("lane", false) {
            during.elsewhere(
                86,
                &[Change::Unlink("/second"), Change::Unlink("/folder/alias")],
            );
        }
    });
    let committed = result.unwrap_or_else(|failed| panic!("{failed:?}"));
    assert!(published(&committed));
    assert!(committed.merge.unwrap().lane_paths.is_some());
    let told = scene.told.take();
    let root = scene.mount.root_serial();
    assert!(told.contains(&format!("the name second in {root}")));
    assert!(told.contains(&format!("the name alias in {folder}")));
    assert!(!told.iter().any(|line| line.starts_with("wait for answers")));
    scene.end();
}
