//! layerfs-project#471: what is written through a held catalog is refused
//! `Conflict("holder label is gone")`, and nothing of it is written, once the
//! label it names is released, uncertain or retained `done`: on SQLite and on
//! PostgreSQL, where the question about the label costs no round trip.
//!
//! The PostgreSQL half needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::support;
use layerfs_history::records::{
    BranchMergeRequest, ForkRequest, ForkSource, GcIntent, GcIntentKind, GcScopeKind, MergeHead,
    MergeSide, StackInitialization,
};
use layerfs_history::{BranchId, HistoryCatalog, HistoryError, HistoryResult, LayerId, NodeId};
use layerfs_persistence::{
    Fused, HistoryProvider, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::StoragePolicy;
use support::pg::{catalog, commit, commit_request, layer_request, project, url, Schema};
use support::{branch_id, name, root, stack, Temp};

const CURSOR: [u8; 32] = [87; 32];
const GONE: HistoryError = HistoryError::Conflict("holder label is gone");

#[derive(Clone, Copy, Debug, PartialEq)]
enum Writer {
    Commit,
    Fused,
    MergeNew,
    MergeInto,
    Publish,
    Init,
}
use Writer::*;
const WRITERS: [Writer; 6] = [Commit, Fused, MergeNew, MergeInto, Publish, Init];

/// Project `tag` as `writer` needs it, and a second one to be created. It
/// takes the identities `tag` to `tag + 2`.
struct Case {
    writer: Writer,
    tag: u8,
    work: BranchId,
    genesis: LayerId,
}

impl Case {
    fn new(history: &dyn HistoryCatalog, writer: Writer, tag: u8) -> Self {
        let (stack, work, genesis) = project(history, tag);
        if matches!(writer, MergeNew | MergeInto | Publish) {
            commit(history, work, tag);
        }
        if writer == MergeInto {
            let (branch, name) = (branch_id(tag + 2), name("side"));
            let source = ForkSource::Layer(genesis);
            let side = ForkRequest {
                stack,
                branch,
                name,
                source,
            };
            history.fork(&side).unwrap();
        }
        Self {
            writer,
            tag,
            work,
            genesis,
        }
    }

    /// Registers this case's label.
    fn label(&self, history: &dyn HistoryCatalog) -> [u8; 16] {
        let (op, branch) = ([self.tag; 16], GcScopeKind::Branch);
        let label = GcIntent::shared(op, GcIntentKind::Mount, branch, self.work.as_slice());
        let label = label.in_project(stack(self.tag).as_slice());
        history.gc_register(&label).unwrap();
        op
    }

    /// Everything a writer here can change, as `history` answers it.
    fn state(&self, history: &dyn HistoryCatalog) -> String {
        let branch = |tag| history.branch(branch_id(tag)).unwrap();
        let stack = |tag| history.layer_stack(stack(tag)).unwrap();
        let (tag, new) = (self.tag, self.tag + 1);
        format!(
            "{:?}",
            (branch(tag), branch(tag + 2), stack(tag), stack(new))
        )
    }

    /// The write itself, ready to go out through any handle.
    fn write(
        &self,
        history: &dyn HistoryCatalog,
    ) -> impl Fn(&HistoryProvider) -> HistoryResult<()> {
        let (writer, tag, work) = (self.writer, self.tag, self.work);
        let head = history.branch(work).unwrap().unwrap().head_commit;
        let commit = commit_request(history, work, root(tag + 1));
        let layer = head.map(|_| layer_request(history, stack(tag), work));
        let genesis = NodeId::Layer(self.genesis);
        let node = head.map_or(genesis, NodeId::Commit);
        let first = match writer {
            MergeInto => MergeSide::Branch(branch_id(tag + 2)),
            _ => MergeSide::Main,
        };
        let merge = BranchMergeRequest {
            stack: stack(tag),
            branch: branch_id(tag + 2),
            name: name("side"),
            sides: [(first, genesis), (MergeSide::Branch(work), node)],
            head: MergeHead::Node(node),
        };
        let init = StackInitialization {
            logical: 10,
            stack: stack(tag + 1),
            name: name(&format!("created-{tag}")),
            scope: root(200),
            profile: root(201),
            genesis_root: root(1),
        };
        move |through| match writer {
            Commit => through.commit_branch(&commit).map(drop),
            Fused => match through.committer().commit(None, stack(tag), &commit, &[]) {
                Err(Fused::History(error)) => Err(error),
                other => {
                    other.unwrap();
                    Ok(())
                }
            },
            MergeNew => through.merge_branch(&merge).map(drop),
            MergeInto => through.merge_into_branch(&merge).map(drop),
            Publish => {
                let layer = layer.as_ref().unwrap();
                through.add_layer_with_root(layer, root(tag + 1)).map(drop)
            }
            Init => {
                let first = branch_id(tag + 1);
                through
                    .initialize_project(&init, first, name("main"))
                    .map(drop)
            }
        }
    }
}

/// Every writer, with its label in every state and with none.
fn refuses_once_the_label_is_gone(history: &HistoryProvider, seed: impl Fn(&[u8; 16], &str)) {
    let mut tag = 1;
    for writer in WRITERS {
        for state in ["none", "live", "released", "uncertain", "flagged", "done"] {
            let case = Case::new(history, writer, tag);
            let op = case.label(history);
            match state {
                "released" => history.gc_release(&op).unwrap(),
                "uncertain" | "flagged" | "done" => seed(&op, state),
                _ => {}
            }
            let before = case.state(history);
            if state == "flagged" {
                let label = GcIntent::shared(
                    op,
                    GcIntentKind::Mount,
                    GcScopeKind::Branch,
                    case.work.as_slice(),
                )
                .in_project(stack(tag).as_slice());
                assert!(history.gc_register(&label).is_err(), "{writer:?}");
            }
            let holder = Some(op).filter(|_| state != "none");
            let written = case.write(history)(&history.held_by(holder));
            if matches!(state, "none" | "live") {
                written.unwrap_or_else(|error| panic!("{writer:?}, {state}: {error}"));
                assert_ne!(before, case.state(history), "{writer:?}, {state}");
            } else {
                assert_eq!(written, Err(GONE), "{writer:?}, {state}");
                assert_eq!(before, case.state(history), "{writer:?}, {state}");
            }
            tag += 3;
        }
    }
}

#[test]
fn sqlite_writers_refuse_once_their_label_is_gone() {
    let temp = Temp::new("held-writers");
    let config = PersistenceConfig::sqlite(temp.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let catalog = catalog(b"held-sqlite", CURSOR, 3);
    let store = SqliteHandles::create(config, StoragePolicy::frozen_default(), &catalog).unwrap();
    refuses_once_the_label_is_gone(&store.history, |op, state| {
        crate::sqlite_legacy(&temp.join("store.sqlite"), op, state, "operator test")
    });
}

#[test]
fn postgresql_writers_refuse_once_their_label_is_gone() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "held_writers");
    let store = schema.create(schema.name.as_bytes(), CURSOR);
    refuses_once_the_label_is_gone(&store.history, |op, state| {
        crate::legacy(&mut schema.admin(), op, state, "operator test")
    });
}

/// The first and the second write of a connection take as many round trips
/// with a label as without one.
#[test]
fn postgresql_asks_about_the_label_in_no_round_trip_of_its_own() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "held_trips");
    let binding = schema.name.as_bytes();
    let store = schema.create(binding, CURSOR);
    let mut tag = 1;
    for writer in WRITERS {
        let mut trips = |held: bool| {
            let session = schema.open(binding, CURSOR).unwrap();
            [(); 2].map(|()| {
                let case = Case::new(&store.history, writer, tag);
                tag += 3;
                let holder = Some(case.label(&store.history)).filter(|_| held);
                let (write, through) =
                    (case.write(&store.history), session.history.held_by(holder));
                let before = session.diagnostics().unwrap().round_trips;
                write(&through).unwrap();
                session.diagnostics().unwrap().round_trips - before
            })
        };
        let (without, with) = (trips(false), trips(true));
        eprintln!("COUNT {writer:?}: first and second write {without:?}, held {with:?}");
        assert_eq!(without, with, "{writer:?}");
    }
}
