//! Real kernel mount: `list_changed` never answers a list that lacks what a
//! Commit holds and calls it complete.
//!
//! A Commit seals the changed rows. They stay uncommitted while it runs and,
//! when it is refused, until they have folded back: the read lists them all
//! along, whichever way it was asked, and the counts of the status and of the
//! list of Workspaces cover them (#1900). A merge that conflicted keeps them in its
//! unpublished base, in no row: the read says `partial` then.
//!
//! Each order between a read and a Commit is fixed by a gate, and nothing is
//! timed: the Commit stops
//! before its publication (`support/gate/history.rs`), the fold waits while
//! the reclaim thread is pinned on another Workspace
//! (`layerfs-store-service/tests/support/reclaim_pin.rs`), or every read of the
//! Store stands still (`support/gate/store.rs`).
use crate::{
    history_gate::{self, Hold, Point},
    installed,
    mounted::{until, Harness},
    reclaim_pin::ReclaimPin,
    rig::{root, Rig},
    store_gate::{Gate, Gated},
};
use layerfs_daemon::{
    store::{ReaderFactory, Store, StoreReader},
    workspace::{Failure, Success},
};
use layerfs_history::{HistoryCatalog, NodeId};
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::daemon::{CommitControl, ReadyMount, Reply, Request};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_storage::{ReservationBlocks, Storage};
use layerfs_vfs::Route;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{path::Path, sync::Arc, time::Duration};

/// The one file of the base.
const FILE: &str = "file-000000";
/// How long the held Commit stays held if nothing releases it.
const LIMIT: Duration = Duration::from_secs(20);

/// One mounted Workspace over a Store of one file. The first publication is
/// held when `held`, by a catalog that registers no mount, so its Commits read
/// the control reader too. Otherwise only the read under test uses that
/// reader, which stops while `gate` is armed.
struct Scene {
    fixture: installed::Fixture,
    store: Arc<Store>,
    harness: Harness,
    ready: ReadyMount,
    gate: Arc<Gate>,
    hold: Option<Hold>,
}
impl Scene {
    fn new(label: &str, held: bool) -> Self {
        let fixture = installed::Fixture::new(1, label);
        let handles = SqliteHandles::open_writable(
            fixture.config.clone(),
            installed::BINDING,
            installed::CURSOR,
        )
        .unwrap();
        let writer = handles.storage.clone();
        let (catalog, hold): (Arc<dyn HistoryCatalog>, _) = if held {
            let point = Point::BeforePublication;
            let (catalog, hold) = history_gate::gated(Arc::new(handles), point, LIMIT);
            (Arc::new(catalog), Some(hold))
        } else {
            (Arc::new(handles.history), None)
        };
        let config = fixture.config.clone();
        let read = move || {
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)
                .unwrap()
        };
        let gate = Gate::new();
        let control = read();
        let control = StoreReader::new(
            Storage::new(Arc::new(Gated {
                inner: control.storage,
                gate: gate.clone(),
            }))
            .unwrap(),
            Arc::new(control.history),
        );
        let factory: ReaderFactory = Arc::new(move |_| {
            let read = read();
            Ok(StoreReader::new(
                Storage::new(read.storage).unwrap(),
                Arc::new(read.history),
            ))
        });
        let store = Arc::new(
            Store::new(
                writer,
                catalog,
                control,
                factory,
                0,
                ReservationBlocks::default(),
                16,
            )
            .unwrap(),
        );
        let harness = Harness::new(store.clone(), &fixture.directory, fixture.branch);
        let ready = harness.mount(1);
        Self {
            fixture,
            store,
            harness,
            ready,
            gate,
            hold,
        }
    }
    fn write(&self, path: &str) {
        std::fs::write(Path::new(&self.ready.directory).join(path), b"new\n").unwrap();
    }
    fn listed(&self, asked: &Asked) -> (Vec<String>, bool) {
        listed(&self.harness, &self.ready, asked)
    }
    /// The changed inodes and names the status counts.
    fn status_counted(&self) -> (u64, u64) {
        let local = self.harness.status(self.ready.token).local.unwrap();
        (local.dirty_inodes, local.dirty_directory_entries)
    }
    /// The changed inodes and names the status counts, which are also those
    /// the list of Workspaces gives.
    fn counted(&self) -> (u64, u64) {
        let counts = self.status_counted();
        let args = [
            ("project", SdkValue::text("installed")),
            ("history", SdkValue::Bool(false)),
        ];
        let done = (self.harness.service).execute_control(&Request::Sdk(SdkCall {
            method: "sandbox.list_workspaces".into(),
            args: SdkValue::map(args),
        }));
        let reply = done.unwrap().reply;
        let Reply::Sdk(answer) = reply else {
            panic!("{reply:?}");
        };
        let Some(SdkValue::List(rows)) = answer.get("workspaces") else {
            panic!("{answer:?}");
        };
        let [row] = rows.as_slice() else {
            panic!("{rows:?}");
        };
        let dirty = [("inodes", counts.0), ("entries", counts.1)]
            .map(|(name, count)| (name, SdkValue::Int(count as i64)));
        assert_eq!(row.get("dirty"), Some(&SdkValue::map(dirty)));
        counts
    }
    /// A Commit over the head the Branch had when it was forked: refused once
    /// it has captured, when a Commit has moved the head since.
    fn refused_commit(&self) {
        let base = self.harness.status(self.ready.token).binding.branch;
        let refused: Result<Success, Failure> =
            (self.harness.service).execute_control(&Request::Commit(
                CommitControl {
                    caller: None,
                    token: self.ready.token,
                    force: false,
                    message: None,
                    expected: Some(NodeId::Layer(base.base_layer)),
                },
                None,
            ));
        let failure = format!("{:?}", refused.expect_err("a Commit over a stale head"));
        assert!(failure.contains("HeadMoved"), "{failure}");
    }
    /// The first Commit, which moves the head, and nothing of it left to
    /// reclaim.
    fn commit_and_settle(&self) {
        self.write("first");
        self.harness.try_commit(self.ready.token).unwrap();
        until("the first Commit is reclaimed", || {
            self.harness.engine(self.ready.token).maintenance_targets == 0
        });
    }
    /// Keeps the reclaim thread on the lock of an independent Workspace of
    /// the owner, outside the Service's registry so listing Workspaces does
    /// not wait on its held lock, until [`Self::unpin`].
    fn pin(&self) -> (Route, ReclaimPin) {
        static PINS: AtomicU64 = AtomicU64::new(1);
        let next = PINS.fetch_add(1, Ordering::Relaxed);
        let mut incarnation = [0x5b; 32];
        incarnation[24..].copy_from_slice(&next.to_be_bytes());
        let client = self.harness.owner.client();
        let route = client.open(None, incarnation, [9; 32]).unwrap();
        (route, ReclaimPin::hold(&client, route))
    }
    fn unpin(&self, (route, pin): (Route, ReclaimPin)) {
        pin.release();
        let client = self.harness.owner.client();
        client.close(route).unwrap();
        client.retire_namespace(route.namespace()).unwrap();
    }
    fn end(self) {
        assert_eq!(self.gate.observe().expired, 0);
        self.harness.unmount(&self.ready);
        self.harness.stop();
        drop((self.hold, self.store));
        self.fixture.cleanup();
    }
}

/// What `list_changed` answers.
fn answered(harness: &Harness, ready: &ReadyMount, asked: &Asked) -> SdkValue {
    let mut args = vec![("path".to_owned(), SdkValue::text(&ready.directory))];
    args.extend(asked.iter().cloned());
    let done = harness.service.execute_control(&Request::Sdk(SdkCall {
        method: "backend.daemon.workspace.list_changed".into(),
        args: SdkValue::Map(args),
    }));
    let Reply::Sdk(answer) = done.unwrap().reply else {
        panic!("list_changed was not answered");
    };
    answer
}
/// The paths one `list_changed` answers, and whether it says `partial`.
fn listed(harness: &Harness, ready: &ReadyMount, asked: &Asked) -> (Vec<String>, bool) {
    let answer = answered(harness, ready, asked);
    let Some(SdkValue::List(entries)) = answer.get("entries") else {
        panic!("{answer:?}");
    };
    let paths = (entries.iter())
        .map(|entry| entry.get_text("path").unwrap().to_owned())
        .collect();
    (paths, answer.get_bool("partial"))
}

/// The arguments of one way to ask.
type Asked = Vec<(String, SdkValue)>;

/// The bounded read, one page, and the read of one folder.
fn ways() -> [(&'static str, Asked); 3] {
    let one = |name: &str, value| vec![(name.to_owned(), value)];
    [
        ("bounded", Vec::new()),
        ("page", one("limit", SdkValue::Int(8))),
        ("folder", one("under", SdkValue::text("/new"))),
    ]
}

/// What each of [`ways`] answers now.
fn answers(scene: &Scene) -> Vec<(&'static str, Vec<String>, bool)> {
    (ways().into_iter())
        .map(|(way, asked)| {
            let (paths, partial) = scene.listed(&asked);
            (way, paths, partial)
        })
        .collect()
}

/// `paths` and `partial` from each of [`ways`].
fn each(paths: &[&str], partial: bool) -> Vec<(&'static str, Vec<String>, bool)> {
    let paths: Vec<_> = paths.iter().map(|path| (*path).to_owned()).collect();
    (ways().into_iter())
        .map(|(way, _)| (way, paths.clone(), partial))
        .collect()
}

#[test]
fn changes_a_running_commit_holds_are_listed() {
    let scene = Scene::new("changed-in-flight", true);
    let hold = scene.hold.as_ref().unwrap();
    std::fs::create_dir(Path::new(&scene.ready.directory).join("new")).unwrap();
    scene.write("new/file");
    assert_eq!(answers(&scene), each(&["/new", "/new/file"], false));

    std::thread::scope(|scope| {
        let commit = scope.spawn(|| scene.harness.try_commit(scene.ready.token).map(|_| ()));
        assert!(hold.entered(LIMIT), "the Commit did not publish");
        let during = answers(&scene);
        hold.release();
        commit.join().unwrap().unwrap();
        assert_eq!(during, each(&["/new", "/new/file"], false));
    });
    assert!(!hold.expired());
    // Published and installed: nothing is uncommitted, and the list says so.
    assert_eq!(answers(&scene), each(&[], false));
    scene.end();
}

#[test]
fn changes_a_refused_commit_gives_back_are_listed() {
    let scene = Scene::new("changed-folding", false);
    scene.commit_and_settle();
    std::fs::create_dir(Path::new(&scene.ready.directory).join("new")).unwrap();
    scene.write("new/file");

    let unfolded = scene.pin();
    scene.refused_commit();
    let during = answers(&scene);
    scene.unpin(unfolded);
    assert_eq!(during, each(&["/new", "/new/file"], false));
    until("the changes are listed again", || {
        answers(&scene) == each(&["/new", "/new/file"], false)
    });
    scene.end();
}

#[test]
fn changes_a_running_commit_holds_are_counted() {
    let scene = Scene::new("counted-in-flight", true);
    let hold = scene.hold.as_ref().unwrap();
    std::fs::create_dir(Path::new(&scene.ready.directory).join("new")).unwrap();
    scene.write("new/file");
    let whole = scene.counted();
    assert!(whole.0 >= 2 && whole.1 == 2, "{whole:?}");

    std::thread::scope(|scope| {
        let commit = scope.spawn(|| scene.harness.try_commit(scene.ready.token).map(|_| ()));
        assert!(hold.entered(LIMIT), "the Commit did not publish");
        let during = scene.counted();
        hold.release();
        commit.join().unwrap().unwrap();
        assert_eq!(during, whole);
    });
    assert!(!hold.expired());
    assert_eq!(scene.counted(), (0, 0));
    scene.end();
}

#[test]
fn changes_a_refused_commit_gives_back_are_counted() {
    let scene = Scene::new("counted-folding", false);
    scene.commit_and_settle();
    assert_eq!(scene.counted(), (0, 0));
    std::fs::create_dir(Path::new(&scene.ready.directory).join("new")).unwrap();
    scene.write("new/file");
    let whole = scene.counted();

    let unfolded = scene.pin();
    scene.refused_commit();
    let during = scene.counted();
    scene.unpin(unfolded);
    assert_eq!(during, whole);
    until("the changes are given back", || {
        scene.harness.engine(scene.ready.token).maintenance_targets == 0
    });
    assert_eq!(scene.counted(), whole);
    scene.end();
}

#[test]
fn a_merge_that_conflicted_is_not_a_complete_empty_list() {
    let rig = Rig::built("changed-conflict", |source| {
        std::fs::write(source.join("file"), b"base\n").unwrap();
    });
    let (ours, theirs) = (rig.mount(1), rig.mount(2));
    let path = root(&ours).join("file");
    std::fs::write(&path, b"ours\n").unwrap();
    std::fs::write(root(&theirs).join("file"), b"theirs\n").unwrap();
    rig.committed(theirs.token, "the competing change");
    rig.unmount(&theirs);
    let all = || ways().map(|(way, asked)| (way, listed(&rig.harness, &ours, &asked).1));

    let conflicted = rig.commit(ours.token).unwrap().reply;
    assert!(matches!(conflicted, Reply::Conflict(_)), "{conflicted:?}");
    assert_eq!(all(), ways().map(|(way, _)| (way, true)));
    // A page under a path still reads on past changes outside it.
    for name in ["x", "y", "z"] {
        std::fs::write(root(&ours).join(name), b"later\n").unwrap();
    }
    let one = vec![
        ("limit".to_owned(), SdkValue::Int(1)),
        ("under".to_owned(), SdkValue::text("/new")),
    ];
    let page = answered(&rig.harness, &ours, &one);
    assert_eq!(page.get("next"), Some(&SdkValue::Null), "{page:?}");
    assert!(page.get_bool("partial"), "{page:?}");

    std::fs::write(&path, b"both\n").unwrap();
    rig.committed(ours.token, "the resolved merge");
    assert_eq!(all(), ways().map(|(way, _)| (way, false)));
    rig.unmount(&ours);
    rig.finish();
}

/// A list is told from the Workspace alone: one is answered while whoever reads
/// the Store waits, for an edit, a removal and a rename of what the base holds.
#[test]
fn a_store_that_stands_still_holds_no_list_back() {
    let scene = Scene::new("changed-store-still", false);
    scene.commit_and_settle();
    let root = Path::new(&scene.ready.directory);
    std::fs::create_dir(root.join("new")).unwrap();
    for file in ["new/gone", "new/old"] {
        scene.write(file);
    }
    scene.harness.try_commit(scene.ready.token).unwrap();
    scene.write(FILE);
    std::fs::remove_file(root.join("new/gone")).unwrap();
    std::fs::rename(root.join("new/old"), root.join("new/name")).unwrap();
    let below = ["/new/gone", "/new/name", "/new/old"].map(str::to_owned);
    let whole = [&[format!("/{FILE}")][..], &below].concat();

    scene.gate.arm();
    for (way, asked) in ways() {
        let expected = if way == "folder" {
            below.to_vec()
        } else {
            whole.clone()
        };
        assert_eq!(scene.listed(&asked), (expected, false), "{way}");
    }
    assert_eq!(scene.gate.observe().holding, 0);
    scene.gate.release();
    scene.end();
}
