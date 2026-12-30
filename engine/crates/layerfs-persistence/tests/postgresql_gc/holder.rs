//! layerfs-project#471: every writer that registered a label refuses
//! `Conflict("holder label is gone")` and writes nothing once that label is
//! released, marked uncertain or retained `done` — on SQLite and on
//! PostgreSQL. A live label publishes, and a writer that holds no label
//! publishes as before.
//!
//! The last test is seeded: every writer meets every way its label can stop
//! being the row it registered, beside labels that take no part in it and a
//! sibling's unheld write. A model with no SQL says what each case answers
//! and leaves. The seed is printed; `LAYERFS_TEST_SEED` chooses another.
//!
//! The PostgreSQL half needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use super::publication_contract::dummy_publication;
use crate::support;
use layerfs_content::object::hex::hex;
use layerfs_history::records::{
    BranchMergeRequest, CommitMeta, CommitOutcome, CommitVia, ForkRequest, ForkSource, GcIntent,
    GcIntentKind, GcScopeKind, MergeCommit, MergeHead, MergeSide, StackInitialization,
};
use layerfs_history::{
    BranchId, CommitId, HistoryCatalog, HistoryError, HistoryResult, LayerStackId, NodeId,
};
use layerfs_persistence::internals;
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::port::{PackPersistence, Reserve};
use layerfs_storage::StoragePolicy;
use support::pg::{catalog, commit_request, commit_with, layer_request, url, Schema};
use support::Temp;
use support::{branch_id, name, root, stack as stack_id};

const CURSOR: [u8; 32] = [87; 32];

/// One opened Store of either engine.
enum Store {
    /// The folder lives as long as its Store does.
    #[allow(dead_code)]
    Sqlite(SqliteHandles, Temp),
    /// The handles go first; the schema is dropped with what is left.
    #[allow(dead_code)]
    Postgres(PostgresHandles, Schema),
}

impl Store {
    fn history(&self) -> &layerfs_persistence::HistoryProvider {
        match self {
            Self::Sqlite(handles, _) => &handles.history,
            Self::Postgres(handles, _) => &handles.history,
        }
    }

    fn pack(&self) -> i64 {
        let reserve = Reserve {
            packs: 1,
            ordinals: 1,
        };
        match self {
            Self::Sqlite(handles, _) => handles.storage.reserve(reserve).unwrap().first_pack_id,
            Self::Postgres(handles, _) => handles.storage.reserve(reserve).unwrap().first_pack_id,
        }
    }
}

fn stores(label: &str) -> Vec<Store> {
    let temp = Temp::new(label);
    let binding = format!("held-{label}").into_bytes();
    let sqlite = SqliteHandles::create(
        PersistenceConfig::sqlite(temp.join("store.sqlite"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &catalog(&binding, CURSOR, 3),
    )
    .unwrap();
    let mut stores = vec![Store::Sqlite(sqlite, temp)];
    if let Some(url) = url() {
        let schema = Schema::new(url, label);
        let handles = schema.create(&binding, CURSOR);
        stores.push(Store::Postgres(handles, schema));
    }
    stores
}

/// The held writers: what each publishes and the label its call registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Writer {
    Commit,
    Fused,
    MergeNew,
    MergeInto,
    Publish,
    Init,
    FirstBranch,
    Remove,
    Delete,
}

const WRITERS: [Writer; 9] = [
    Writer::Commit,
    Writer::Fused,
    Writer::MergeNew,
    Writer::MergeInto,
    Writer::Publish,
    Writer::Init,
    Writer::FirstBranch,
    Writer::Remove,
    Writer::Delete,
];

/// What a label can be in when its writer publishes.
#[derive(Clone, Copy, Debug)]
enum State {
    Live,
    Released,
    Uncertain,
    Done,
}

const STATES: [State; 4] = [State::Live, State::Released, State::Uncertain, State::Done];

/// One case: its own project (identity `n * 5 + 1`), Branches (`n * 5 + k`)
/// and label, so no two cases share one.
struct Case {
    stack: LayerStackId,
    work: BranchId,
    created: LayerStackId,
    gone: Option<BranchId>,
    merge: Option<(BranchMergeRequest, BranchId)>,
}

impl Case {
    fn new(history: &dyn HistoryCatalog, n: u8, writer: Writer) -> Self {
        let id = |k: u8| u8::try_from(usize::from(n) * 5 + usize::from(k)).unwrap();
        let (stack, work, genesis) = support::pg::project(history, id(1));
        let mut case = Self {
            stack,
            work,
            created: stack_id(id(2)),
            gone: None,
            merge: None,
        };
        let fork = |branch, name: &str| {
            history
                .fork(&ForkRequest {
                    stack,
                    branch,
                    name: support::name(name),
                    source: ForkSource::Layer(genesis),
                })
                .unwrap();
            branch
        };
        match writer {
            Writer::Publish => {
                commit_with(history, work, root(id(3)));
            }
            Writer::Remove => case.gone = Some(fork(branch_id(id(3)), &format!("gone-{n}"))),
            Writer::MergeNew | Writer::MergeInto => {
                let commit = commit_with(history, work, root(id(3))).id;
                let target = branch_id(id(4));
                let (sides, head) = if writer == Writer::MergeInto {
                    // The existing Branch `target`, still at the genesis
                    // Layer, moves forward to `work`'s Commit.
                    fork(target, &format!("ff-{n}"));
                    (
                        [
                            (MergeSide::Branch(target), NodeId::Layer(genesis)),
                            (MergeSide::Branch(work), NodeId::Commit(commit)),
                        ],
                        MergeHead::Node(NodeId::Commit(commit)),
                    )
                } else {
                    let side = fork(branch_id(n + 200), &format!("side-{n}"));
                    (
                        [
                            (MergeSide::Branch(work), NodeId::Commit(commit)),
                            (MergeSide::Branch(side), NodeId::Layer(genesis)),
                        ],
                        MergeHead::Commit(Box::new(MergeCommit {
                            base: genesis,
                            parent: Some(commit),
                            second_parent: NodeId::Layer(genesis),
                            root: root(n * 5),
                            meta: CommitMeta::new(CommitVia::Merge),
                            time_ms: None,
                        })),
                    )
                };
                case.merge = Some((
                    BranchMergeRequest {
                        stack,
                        branch: target,
                        name: support::name(&format!("target-{n}")),
                        sides,
                        head,
                    },
                    target,
                ));
            }
            _ => {}
        }
        case
    }

    fn initialization(&self) -> StackInitialization {
        StackInitialization {
            logical: 10,
            stack: self.created,
            name: name(&format!("project-{}", self.created.as_slice()[1])),
            scope: root(200),
            profile: root(201),
            genesis_root: root(1),
        }
    }

    /// The label `writer`'s call registers.
    fn label(&self, writer: Writer) -> GcIntent {
        let op = [self.stack.as_slice()[1]; 16];
        let project = Some(format!("project-{}", self.stack.as_slice()[1]));
        let (kind, scope, id) = match writer {
            Writer::Commit | Writer::Fused => {
                return GcIntent::shared(
                    op,
                    GcIntentKind::Mount,
                    GcScopeKind::Branch,
                    self.work.as_slice(),
                )
                .in_project(self.stack.as_slice())
                .named(project.as_deref(), Some("work"))
            }
            Writer::Init | Writer::FirstBranch => {
                return GcIntent::shared(
                    op,
                    GcIntentKind::Init,
                    GcScopeKind::Project,
                    self.created.as_slice(),
                )
                .named(project.as_deref(), None)
                .with_phase(Some("init"))
            }
            Writer::Remove => {
                return GcIntent::shared(
                    op,
                    GcIntentKind::Removal,
                    GcScopeKind::Branch,
                    self.gone.unwrap().as_slice(),
                )
                .in_project(self.stack.as_slice())
                .named(project.as_deref(), Some("gone"))
                .with_phase(Some("retire"))
            }
            Writer::Delete => (
                GcIntentKind::Removal,
                GcScopeKind::Project,
                self.stack.as_slice(),
            ),
            _ => (
                GcIntentKind::Merge,
                GcScopeKind::Project,
                self.stack.as_slice(),
            ),
        };
        GcIntent::shared(op, kind, scope, id)
            .named(project.as_deref(), Some("work"))
            .with_phase(Some("publish").filter(|_| writer == Writer::Publish))
    }

    /// What `writer` changes, read from published history.
    fn state(&self, history: &dyn HistoryCatalog, writer: Writer) -> String {
        let branch = |id: BranchId| {
            format!(
                "{:?}",
                history
                    .branch_snapshot(id)
                    .unwrap()
                    .map(|found| (found.branch, found.effective_root))
            )
        };
        let stack = |id: LayerStackId| format!("{:?}", history.layer_stack(id).unwrap());
        match writer {
            Writer::Commit | Writer::Fused => branch(self.work),
            Writer::Publish => stack(self.stack),
            Writer::MergeNew | Writer::MergeInto => branch(self.merge.as_ref().unwrap().1),
            Writer::Init => stack(self.created),
            Writer::FirstBranch => format!(
                "{} {:?}",
                stack(self.created),
                history
                    .branch_named(self.created, &name("main"))
                    .unwrap()
                    .map(|found| found.id)
            ),
            Writer::Remove => branch(self.gone.unwrap()),
            Writer::Delete => stack(self.stack),
        }
    }

    /// The held publication `writer` makes under `label`.
    fn publish(&self, store: &Store, n: u8, writer: Writer, label: &GcIntent) -> HistoryResult<()> {
        let history = store.history();
        let held = label.op_id;
        match writer {
            Writer::Commit => history
                .commit_branch_held(&commit_request(history, self.work, root(n * 5 + 1)), held)
                .map(drop),
            Writer::Fused => {
                let publication = dummy_publication(store.pack(), n * 5 + 1);
                let request = commit_request(history, self.work, root(n * 5 + 1));
                store
                    .history()
                    .committer()
                    .commit_with_holder(Some(&publication), self.stack, &request, &[], Some(held))
                    .map(drop)
                    .map_err(|error| match error {
                        layerfs_persistence::Fused::History(error) => error,
                        _ => HistoryError::Integrity("fused Commit"),
                    })
            }
            Writer::MergeNew | Writer::MergeInto => history
                .merge_held(
                    &self.merge.as_ref().unwrap().0,
                    writer == Writer::MergeInto,
                    held,
                )
                .map(drop),
            Writer::Publish => history
                .add_layer_held(
                    &layer_request(history, self.stack, self.work),
                    root(n * 5 + 1),
                    held,
                )
                .map(drop),
            Writer::Init => history
                .initialize_layerstack_held(&self.initialization(), held)
                .map(drop),
            Writer::FirstBranch => history
                .initialize_project_with_holder(
                    &self.initialization(),
                    branch_id(n * 5 + 4),
                    name("main"),
                    Some(held),
                )
                .map(drop),
            Writer::Remove => history.gc_remove_branch_held(self.gone.unwrap(), 1_000, label),
            Writer::Delete => history
                .gc_delete_stack_held(self.stack, 1_000, label)
                .map(drop),
        }
    }
}

fn gone(error: &HistoryError) -> bool {
    *error == internals::holder_gone()
}

#[test]
fn every_held_writer_refuses_once_its_label_is_gone() {
    for store in stores("holder") {
        let history = store.history();
        let mut n = 2u8;
        for writer in WRITERS {
            for state in STATES {
                let case = Case::new(history, n, writer);
                let label = case.label(writer);
                history.gc_register(&label).unwrap();
                match state {
                    State::Released => history.gc_release(&label.op_id).unwrap(),
                    State::Uncertain => assert!(history.gc_mark_uncertain(&label.op_id).unwrap()),
                    State::Done => assert!(history
                        .gc_release_done(&label.op_id, "operator test")
                        .unwrap()),
                    State::Live => {}
                }
                let before = case.state(history, writer);
                let outcome = case.publish(&store, n, writer, &label);
                match state {
                    State::Live => {
                        outcome.unwrap_or_else(|error| {
                            panic!("{writer:?} with a live label: {error}")
                        });
                        assert_ne!(before, case.state(history, writer), "{writer:?} published");
                        history.gc_release(&label.op_id).unwrap();
                    }
                    state => {
                        assert!(
                            matches!(&outcome, Err(error) if gone(error)),
                            "{writer:?} with a {state:?} label: {outcome:?}"
                        );
                        assert_eq!(
                            before,
                            case.state(history, writer),
                            "{writer:?} wrote nothing"
                        );
                    }
                }
                n += 1;
            }
        }
        assert_eq!(n, 2 + 9 * 4);
    }
}

#[test]
fn writers_that_hold_no_label_publish_as_before() {
    for store in stores("unheld") {
        let history = store.history();
        let (stack, work, genesis) = support::pg::project(history, 251);
        assert!(matches!(
            history
                .commit_branch(&commit_request(history, work, root(3)))
                .unwrap(),
            CommitOutcome::Committed { .. }
        ));
        let commit = commit_with(history, work, root(4));
        let merged = branch_id(246);
        let side = branch_id(247);
        history
            .fork(&ForkRequest {
                stack,
                branch: side,
                name: name("side"),
                source: ForkSource::Layer(genesis),
            })
            .unwrap();
        history
            .merge_branch(&BranchMergeRequest {
                stack,
                branch: merged,
                name: name("merged"),
                sides: [
                    (MergeSide::Branch(work), NodeId::Commit(commit.id)),
                    (MergeSide::Branch(side), NodeId::Layer(genesis)),
                ],
                head: MergeHead::Node(NodeId::Commit(commit.id)),
            })
            .unwrap();
        // The exact pair published once is revalidated with no label and
        // answers UpToDate; a pair that is not published writes nothing.
        let request = layer_request(history, stack, work);
        let published = match history.add_layer(&request).unwrap() {
            layerfs_history::records::AddLayerOutcome::Added { layer } => layer.id,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            history.revalidate_layer(&request).unwrap(),
            layerfs_history::records::AddLayerOutcome::UpToDate { layer: published }
        );
        assert_eq!(
            history
                .revalidate_layer(&layer_request(history, stack, merged))
                .unwrap_err(),
            HistoryError::Conflict("published Layer")
        );
        assert_eq!(
            history.layer_stack(stack).unwrap().unwrap().head_layer,
            published
        );
        history
            .initialize_layerstack(&StackInitialization {
                logical: 10,
                stack: stack_id(250),
                name: name("unheld"),
                scope: root(200),
                profile: root(201),
                genesis_root: root(1),
            })
            .unwrap();
        history
            .initialize_project(
                &StackInitialization {
                    logical: 10,
                    stack: stack_id(249),
                    name: name("first"),
                    scope: root(200),
                    profile: root(201),
                    genesis_root: root(1),
                },
                branch_id(248),
                name("main"),
            )
            .unwrap();
        assert!(history
            .gc_intents(GcScopeKind::Project, stack.as_slice())
            .unwrap()
            .is_empty());
    }
}

/// What the writer's label is when it publishes. [`Label::Live`] is the row
/// the writer registered; each other is a way that row stops being it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Label {
    Live,
    Gone,
    Uncertain,
    Done,
    Kind,
    ScopeKind,
    ScopeId,
}

const LABELS: [Label; 7] = [
    Label::Live,
    Label::Gone,
    Label::Uncertain,
    Label::Done,
    Label::Kind,
    Label::ScopeKind,
    Label::ScopeId,
];

/// The test's one source of randomness (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn op(&mut self) -> [u8; 16] {
        let (first, second) = (self.next().to_le_bytes(), self.next().to_le_bytes());
        let mut op = [0; 16];
        op[..8].copy_from_slice(&first);
        op[8..].copy_from_slice(&second);
        op
    }

    fn shuffle(&mut self, cases: &mut [(usize, usize)]) {
        for at in (1..cases.len()).rev() {
            cases.swap(at, self.below(at + 1));
        }
    }
}

/// A value this test binds.
#[derive(Clone)]
enum Value {
    Bytes(Vec<u8>),
    Text(String),
    Nothing,
}

impl Value {
    fn text(&self) -> String {
        match self {
            Self::Bytes(bytes) => hex(bytes),
            Self::Text(text) => text.clone(),
            Self::Nothing => "-".to_owned(),
        }
    }
}

/// The test's own way to the Store's tables, beside the catalog's: the
/// PostgreSQL schema, on one connection; the SQLite file, one connection per
/// statement, because the Store's writer refuses while another connection of
/// this process holds it.
enum Tables {
    Sqlite(std::path::PathBuf),
    Postgres(postgres::Client),
}

impl Tables {
    fn open(store: &Store) -> Self {
        match store {
            Store::Sqlite(_, temp) => Self::Sqlite(temp.join("store.sqlite")),
            Store::Postgres(_, schema) => Self::Postgres(schema.admin()),
        }
    }

    /// `sql` with `values` bound to `$1`, `$2`, … as they appear, and its
    /// rows as text, bytes in hex.
    fn run(&mut self, sql: &str, values: &[Value]) -> Vec<Vec<String>> {
        match self {
            Self::Sqlite(path) => {
                let aux = rusqlite::Connection::open(path.as_path()).unwrap();
                let mut statement = aux.prepare(sql).unwrap();
                let columns = statement.column_count();
                let bound = values.iter().map(|value| match value {
                    Value::Bytes(bytes) => rusqlite::types::Value::Blob(bytes.clone()),
                    Value::Text(text) => rusqlite::types::Value::Text(text.clone()),
                    Value::Nothing => rusqlite::types::Value::Null,
                });
                let mut rows = Vec::new();
                let mut found = statement.query(rusqlite::params_from_iter(bound)).unwrap();
                while let Some(row) = found.next().unwrap() {
                    rows.push(
                        (0..columns)
                            .map(|at| match row.get_ref(at).unwrap() {
                                rusqlite::types::ValueRef::Blob(bytes) => hex(bytes),
                                rusqlite::types::ValueRef::Integer(int) => int.to_string(),
                                rusqlite::types::ValueRef::Text(text) => {
                                    String::from_utf8(text.to_vec()).unwrap()
                                }
                                other => panic!("{other:?}"),
                            })
                            .collect(),
                    );
                }
                rows
            }
            Self::Postgres(client) => {
                let owned: Vec<Box<dyn postgres::types::ToSql + Sync + '_>> = values
                    .iter()
                    .map(|value| -> Box<dyn postgres::types::ToSql + Sync + '_> {
                        match value {
                            Value::Bytes(bytes) => Box::new(bytes.as_slice()),
                            Value::Text(text) => Box::new(text.as_str()),
                            Value::Nothing => Box::new(None::<&str>),
                        }
                    })
                    .collect();
                let bound: Vec<&(dyn postgres::types::ToSql + Sync)> =
                    owned.iter().map(|value| &**value).collect();
                client
                    .query(sql, &bound)
                    .unwrap()
                    .iter()
                    .map(|row| {
                        (0..row.len())
                            .map(|at| match *row.columns()[at].type_() {
                                postgres::types::Type::BYTEA => hex(&row.get::<_, Vec<u8>>(at)),
                                postgres::types::Type::INT8 | postgres::types::Type::INT4 => {
                                    row.get::<_, i64>(at).to_string()
                                }
                                _ => row.get::<_, String>(at),
                            })
                            .collect()
                    })
                    .collect()
            }
        }
    }
}

/// The labels `ops` as text: operation id, kind, scope kind, scope id, state
/// and uncertain flag.
fn labels(tables: &mut Tables, ops: &[[u8; 16]]) -> Vec<Vec<String>> {
    let holes: Vec<String> = (1..=ops.len()).map(|at| format!("${at}")).collect();
    let values: Vec<Value> = ops.iter().map(|op| Value::Bytes(op.to_vec())).collect();
    tables.run(
        &format!(
            "SELECT op_id, kind, scope_kind, scope_id, state, \
             CASE WHEN uncertain THEN '1' ELSE '0' END FROM gc_intent \
             WHERE op_id IN ({}) ORDER BY op_id",
            holes.join(", ")
        ),
        &values,
    )
}

/// How many rows the history tables hold and how many projects have had
/// their epoch bumped: what a publication adds to it and a refusal leaves.
fn ledger(tables: &mut Tables) -> Vec<String> {
    tables
        .run(
            "SELECT (SELECT count(*) FROM \"commit\"), (SELECT count(*) FROM layer), \
             (SELECT count(*) FROM branch), (SELECT count(*) FROM layer_stack), \
             (SELECT count(*) FROM branch_retired), (SELECT count(*) FROM layer_stack_retired), \
             (SELECT count(*) FROM project_epoch WHERE epoch > 0)",
            &[],
        )
        .remove(0)
}

/// What one publication of `writer` adds to [`ledger`], cell for cell.
fn added(writer: Writer) -> [i64; 7] {
    match writer {
        Writer::Commit | Writer::Fused => [1, 0, 0, 0, 0, 0, 0],
        Writer::MergeNew => [1, 0, 1, 0, 0, 0, 0],
        Writer::MergeInto => [0; 7],
        Writer::Publish => [0, 1, 0, 0, 0, 0, 0],
        Writer::Init => [0, 1, 0, 1, 0, 0, 0],
        Writer::FirstBranch => [0, 1, 1, 1, 0, 0, 0],
        Writer::Remove => [0, 0, 0, 0, 1, 0, 1],
        Writer::Delete => [0, 0, 0, 0, 0, 1, 1],
    }
}

/// The authority bytes of an identity no case makes itself: two marker
/// bytes around the case's number, where a case's own are all one byte.
fn marked(n: u8) -> [u8; 16] {
    let mut body = [0xCE; 16];
    body[1] = n;
    body
}

/// The owner tokens of a label whose owner an admission can prove gone: a pid
/// that cannot exist, in this namespace and of this boot.
#[cfg(target_os = "linux")]
fn dead_owner(op: [u8; 16]) -> (String, String) {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let boot = u128::from_str_radix(boot.trim().replace('-', "").as_str(), 16).unwrap();
    let namespace = std::fs::read_link("/proc/self/ns/pid").unwrap();
    let namespace = namespace.to_string_lossy();
    let namespace = namespace.trim_start_matches("pid:[").trim_end_matches(']');
    (
        format!("pid:{}@0@ns:{namespace}", i32::MAX),
        format!("boot:{boot:032x}:op:{}", hex(&op)),
    )
}

#[cfg(not(target_os = "linux"))]
fn dead_owner(_: [u8; 16]) -> (String, String) {
    unreachable!("a dead owner is drawn on Linux only")
}

/// A label beside the writer's that takes no part in its publication, and
/// the values of its row: operation id, kind, scope kind, scope id, project,
/// Branch, owner runtime, owner boot, state and uncertain flag. With `near`,
/// now and then a mount on a sibling Branch of the writer's project;
/// otherwise a label of any kind at a scope no case names. Its owner is
/// alive, gone (Linux) or uncertain.
fn sibling(rng: &mut Rng, near: Option<(String, BranchId)>) -> ([u8; 16], Vec<Value>) {
    let text = |what: &str| Value::Text(what.to_owned());
    let liveness = if cfg!(target_os = "linux") {
        rng.below(3)
    } else {
        rng.below(2) * 2
    };
    let op = rng.op();
    let (kind, scope, id, project, branch) = match near {
        Some((project, branch)) if rng.below(2) == 0 => (
            text("mount"),
            text("branch"),
            Value::Bytes(branch.as_slice().to_vec()),
            Value::Text(project),
            text("control"),
        ),
        _ => {
            let kind = [
                GcIntentKind::Mount,
                GcIntentKind::Init,
                GcIntentKind::Merge,
                GcIntentKind::Removal,
            ][rng.below(4)]
            .as_str();
            let (scope, first) = [("project", 0x31), ("branch", 0x11)][rng.below(2)];
            (
                text(kind),
                text(scope),
                Value::Bytes(std::iter::once(first).chain(op).collect()),
                text(&format!("far-{kind}")),
                text("far"),
            )
        }
    };
    let (state, flag) = [("live", "0"), ("live", "0"), ("uncertain", "1")][liveness];
    let owner = (liveness == 1).then(|| dead_owner(op));
    let (runtime, boot) = owner.map_or((Value::Nothing, Value::Nothing), |owner| {
        (Value::Text(owner.0), Value::Text(owner.1))
    });
    (
        op,
        vec![
            Value::Bytes(op.to_vec()),
            kind,
            scope,
            id,
            project,
            branch,
            runtime,
            boot,
            text(state),
            text(flag),
        ],
    )
}

/// A label's row as the model writes it, of the values [`sibling`] answers.
fn row(values: &[Value]) -> Vec<String> {
    values
        .iter()
        .take(4)
        .chain(values.iter().skip(8))
        .map(Value::text)
        .collect()
}

/// Makes `label`'s row that of `state`: through the catalog where it has the
/// call and beside it where it has none. Answers the row as the model
/// expects it, or `None` when no row is left. `spare` names a project and a
/// Branch that are not the label's own.
fn make_label(
    tables: &mut Tables,
    history: &dyn HistoryCatalog,
    label: &GcIntent,
    state: Label,
    spare: (LayerStackId, BranchId),
    rng: &mut Rng,
) -> Option<Vec<String>> {
    let op = || Value::Bytes(label.op_id.to_vec());
    // Another id of the label's own scope kind, and one of the other kind.
    let (own, other) = if label.scope_kind == GcScopeKind::Branch {
        (spare.1.as_slice(), ("project", spare.0.as_slice()))
    } else {
        (spare.0.as_slice(), ("branch", spare.1.as_slice()))
    };
    let (mut kind, mut scope, mut id) = (
        label.kind.as_str(),
        label.scope_kind.as_str(),
        label.scope_id.as_slice(),
    );
    let (mut settled, mut flag) = ("live", "0");
    let variant = rng.below(3);
    if state != Label::Gone || variant < 2 {
        history.gc_register(label).unwrap();
    }
    match state {
        Label::Live => {}
        Label::Gone => match variant {
            0 => history.gc_release(&label.op_id).unwrap(),
            1 => {
                tables.run("DELETE FROM gc_intent WHERE op_id = $1", &[op()]);
            }
            _ => {}
        },
        Label::Uncertain => {
            (settled, flag) = match variant {
                0 => {
                    assert!(history.gc_mark_uncertain(&label.op_id).unwrap());
                    ("uncertain", "1")
                }
                1 => {
                    tables.run(
                        "UPDATE gc_intent SET uncertain = '1' WHERE op_id = $1",
                        &[op()],
                    );
                    ("live", "1")
                }
                _ => {
                    tables.run(
                        "UPDATE gc_intent SET state = 'uncertain' WHERE op_id = $1",
                        &[op()],
                    );
                    ("uncertain", "0")
                }
            };
        }
        Label::Done => {
            settled = "done";
            if variant == 0 {
                assert!(history.gc_release_done(&label.op_id, "model").unwrap());
            } else {
                tables.run(
                    "UPDATE gc_intent SET state = 'done' WHERE op_id = $1",
                    &[op()],
                );
            }
        }
        Label::Kind => {
            kind = [
                GcIntentKind::Mount,
                GcIntentKind::Init,
                GcIntentKind::Merge,
                GcIntentKind::Removal,
                GcIntentKind::Compaction,
            ]
            .into_iter()
            .filter(|other| *other != label.kind)
            .collect::<Vec<_>>()[rng.below(4)]
            .as_str();
            tables.run(
                "UPDATE gc_intent SET kind = $1 WHERE op_id = $2",
                &[Value::Text(kind.to_owned()), op()],
            );
        }
        Label::ScopeKind => {
            (scope, id) = other;
            tables.run(
                "UPDATE gc_intent SET scope_kind = $1, scope_id = $2 WHERE op_id = $3",
                &[
                    Value::Text(scope.to_owned()),
                    Value::Bytes(id.to_vec()),
                    op(),
                ],
            );
        }
        Label::ScopeId => {
            id = own;
            tables.run(
                "UPDATE gc_intent SET scope_id = $1 WHERE op_id = $2",
                &[Value::Bytes(id.to_vec()), op()],
            );
        }
    }
    (state != Label::Gone).then(|| {
        vec![
            hex(&label.op_id),
            kind.to_owned(),
            scope.to_owned(),
            hex(id),
            settled.to_owned(),
            flag.to_owned(),
        ]
    })
}

impl Case {
    /// What [`Self::publish`] leaves when it publishes, read from published
    /// history.
    fn published(&self, history: &dyn HistoryCatalog, n: u8, writer: Writer) {
        let head = |branch: BranchId| {
            history
                .branch(branch)
                .unwrap()
                .unwrap()
                .head_commit
                .unwrap()
        };
        let root_of = |commit: CommitId| history.commit(commit).unwrap().unwrap().root;
        match writer {
            Writer::Commit | Writer::Fused => assert_eq!(root_of(head(self.work)), root(n * 5 + 1)),
            Writer::MergeNew => {
                assert_eq!(root_of(head(self.merge.as_ref().unwrap().1)), root(n * 5))
            }
            Writer::MergeInto => assert_eq!(head(self.merge.as_ref().unwrap().1), head(self.work)),
            Writer::Publish => {
                let layer = history
                    .layer(history.layer_stack(self.stack).unwrap().unwrap().head_layer)
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    (layer.source_branch, layer.source_commit, layer.root),
                    (Some(self.work), Some(head(self.work)), root(n * 5 + 1))
                );
            }
            Writer::Init | Writer::FirstBranch => {
                let stack = history.layer_stack(self.created).unwrap().unwrap();
                assert_eq!(
                    (stack.head_layer, stack.name.as_str()),
                    (
                        support::genesis(self.created, root(1)),
                        format!("project-{}", self.created.as_slice()[1]).as_str()
                    )
                );
                if writer == Writer::FirstBranch {
                    assert!(history
                        .branch_named(self.created, &name("main"))
                        .unwrap()
                        .is_some());
                }
            }
            Writer::Remove => {
                assert!(history
                    .branch_snapshot(self.gone.unwrap())
                    .unwrap()
                    .is_none())
            }
            Writer::Delete => assert!(history.layer_stack(self.stack).unwrap().is_none()),
        }
    }

    /// [`Self::publish`] with no label read.
    fn unheld(&self, store: &Store, n: u8, writer: Writer, label: &GcIntent) -> HistoryResult<()> {
        let history = store.history();
        let request = commit_request(history, self.work, root(n * 5 + 1));
        match writer {
            Writer::Commit => history.commit_branch(&request).map(drop),
            Writer::Fused => store
                .history()
                .committer()
                .commit_with_holder(
                    Some(&dummy_publication(store.pack(), n * 5 + 1)),
                    self.stack,
                    &request,
                    &[],
                    None,
                )
                .map(drop)
                .map_err(|error| match error {
                    layerfs_persistence::Fused::History(error) => error,
                    _ => HistoryError::Integrity("fused Commit"),
                }),
            Writer::MergeNew | Writer::MergeInto => (if writer == Writer::MergeInto {
                history.merge_into_branch(&self.merge.as_ref().unwrap().0)
            } else {
                history.merge_branch(&self.merge.as_ref().unwrap().0)
            })
            .map(drop),
            Writer::Publish => history
                .add_layer_with_root(
                    &layer_request(history, self.stack, self.work),
                    root(n * 5 + 1),
                )
                .map(drop),
            Writer::Init => history
                .initialize_layerstack(&self.initialization())
                .map(drop),
            Writer::FirstBranch => history
                .initialize_project(&self.initialization(), branch_id(n * 5 + 4), name("main"))
                .map(drop),
            Writer::Remove => history.gc_remove_branch(self.gone.unwrap(), 1_000, label),
            Writer::Delete => history.gc_delete_stack(self.stack, 1_000, label).map(drop),
        }
    }
}

/// How often each writer and each label state ran on one engine.
#[derive(Default)]
struct Seen {
    writers: [usize; WRITERS.len()],
    labels: [usize; LABELS.len()],
}

/// One case with what stands beside it: a Branch of its project that
/// publishes with no label, and up to three labels that take no part.
struct Trial<'a> {
    store: &'a Store,
    tables: &'a mut Tables,
    n: u8,
    rng: Rng,
    context: String,
}

impl Trial<'_> {
    fn run(mut self, at: (usize, usize), seen: &mut Seen) {
        let (writer, label) = (WRITERS[at.0], LABELS[at.1]);
        let context = self.context.as_str();
        let history = self.store.history();
        let case = Case::new(history, self.n, writer);
        let control = BranchId::from_authority(marked(self.n));
        history
            .fork(&ForkRequest {
                stack: case.stack,
                branch: control,
                name: name(&format!("control-{}", self.n)),
                source: ForkSource::Layer(support::genesis(case.stack, root(1))),
            })
            .unwrap();
        let mut intent = case.label(writer);
        intent.op_id = self.rng.op();
        let own = make_label(
            self.tables,
            history,
            &intent,
            label,
            (
                LayerStackId::from_authority(marked(self.n)),
                BranchId::from_authority(marked(self.n)),
            ),
            &mut self.rng,
        );
        // A project's deletion reads every label of that project; a Branch
        // removal reads none but its own Branch's, and a publication none.
        let near = (writer != Writer::Delete)
            .then(|| (format!("project-{}", case.stack.as_slice()[1]), control));
        let siblings: Vec<([u8; 16], Vec<Value>)> = (0..self.rng.below(4))
            .map(|_| sibling(&mut self.rng, near.clone()))
            .collect();
        for (_, values) in &siblings {
            self.tables.run(
                "INSERT INTO gc_intent (op_id, kind, scope_kind, scope_id, project, branch, \
                 owner_runtime, owner_boot, state, uncertain, updated_ms) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10 = '1', 0)",
                values,
            );
        }
        let mut ops = vec![intent.op_id];
        ops.extend(siblings.iter().map(|(op, _)| *op));
        let mut model: Vec<Vec<String>> = own
            .into_iter()
            .chain(siblings.iter().map(|(_, values)| row(values)))
            .collect();
        model.sort();
        assert_eq!(
            labels(self.tables, &ops),
            model,
            "{context}: the labels as made"
        );

        // The sibling publishes before a writer whose label is live and after
        // one that was refused; a project's deletion ends its project.
        let early = label == Label::Live || writer == Writer::Delete;
        if early {
            commit_with(history, control, root(self.n + 7));
        }
        let before = (case.state(history, writer), ledger(self.tables));
        let outcome = case.publish(self.store, self.n, writer, &intent);
        seen.writers[at.0] += 1;
        seen.labels[at.1] += 1;
        let mut added = added(writer);
        if label == Label::Live {
            outcome.unwrap_or_else(|error| panic!("{context}: {error}"));
        } else {
            assert!(
                matches!(&outcome, Err(error) if gone(error)),
                "{context}: {outcome:?}"
            );
            assert_eq!(
                (case.state(history, writer), ledger(self.tables)),
                before,
                "{context}: the refusal wrote nothing"
            );
            case.unheld(self.store, self.n, writer, &intent)
                .unwrap_or_else(|error| {
                    panic!("{context}: the same publication with no label: {error}")
                });
            if !early {
                commit_with(history, control, root(self.n + 7));
                added[0] += 1;
            }
        }
        case.published(history, self.n, writer);
        let after = ledger(self.tables);
        assert_eq!(after.len(), before.1.len(), "{context}: the ledger");
        for (cell, ((was, added), now)) in before.1.iter().zip(added).zip(after).enumerate() {
            assert_eq!(
                was.parse::<i64>().unwrap() + added,
                now.parse::<i64>().unwrap(),
                "{context}: what the publication added, ledger cell {cell}"
            );
        }
        assert_eq!(
            labels(self.tables, &ops),
            model,
            "{context}: no label changed"
        );
    }
}

/// The fence as a model with no SQL: a publication whose label is exactly the
/// live row it registered publishes and adds what it should; any other label,
/// or none, refuses `holder label is gone` and writes nothing, while the
/// same publication with no label and a sibling Branch still publish. Labels
/// beside the writer's, alive, gone or uncertain, never change.
///
/// Every writer meets every label state once on each engine, in a seeded
/// order, with a seeded operation id, up to three labels beside it and a
/// seeded way for each state (released, deleted, never registered; marked
/// through the catalog or written beside it; another kind, scope kind or
/// scope id). `LAYERFS_TEST_SEED` chooses the seed; the printed one repeats
/// a failure.
#[test]
fn seeded_labels_and_siblings_match_a_model_of_the_fence() {
    let seed = std::env::var("LAYERFS_TEST_SEED")
        .ok()
        .and_then(|text| {
            let text = text.trim();
            text.parse::<u64>()
                .ok()
                .or_else(|| u64::from_str_radix(text.trim_start_matches("0x"), 16).ok())
        })
        .unwrap_or(0x0000_0471_2026_1229);
    let mut cases: Vec<(usize, usize)> = (0..WRITERS.len())
        .flat_map(|writer| (0..LABELS.len()).map(move |label| (writer, label)))
        .collect();
    Rng(seed).shuffle(&mut cases);
    println!(
        "HOLDER_MODEL seed={seed} trials={} on an engine",
        cases.len()
    );
    let mut seen = [Seen::default(), Seen::default()];
    // A case takes five of the 256 identities an engine has: two Stores.
    for half in 0..2 {
        for (engine, store) in stores(&format!("model{half}")).into_iter().enumerate() {
            let mut tables = Tables::open(&store);
            for (at, (writer, label)) in cases.iter().enumerate().skip(half * 32).take(32) {
                Trial {
                    context: format!(
                        "case {at}, {:?} with {:?}, seed {seed}",
                        WRITERS[*writer], LABELS[*label]
                    ),
                    store: &store,
                    tables: &mut tables,
                    n: u8::try_from(at % 32 + 2).unwrap(),
                    rng: Rng(seed ^ (at as u64).wrapping_mul(0xa24b_aed4_963e_e407)),
                }
                .run((*writer, *label), &mut seen[engine]);
            }
        }
    }
    let ran: Vec<&Seen> = seen
        .iter()
        .filter(|seen| seen.writers.iter().any(|count| *count > 0))
        .collect();
    println!("HOLDER_MODEL seed={seed} engines={}", ran.len());
    for seen in ran {
        assert!(
            seen.writers.iter().all(|count| *count >= LABELS.len()),
            "every writer met every label state: {:?}",
            seen.writers
        );
        assert!(
            seen.labels.iter().all(|count| *count >= WRITERS.len()),
            "every label state met every writer: {:?}",
            seen.labels
        );
    }
}
