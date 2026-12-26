//! Fork, publish and merge ask most of their statements in a few messages on
//! PostgreSQL (`HistoryStatements::history_ahead`). A seeded script of them,
//! refused calls among them, answers there what it answers on SQLite, which
//! sends each statement alone. A statement the server refuses in the middle
//! of a message is the call's refusal: nothing is written and the session
//! goes on. A connection that ends at any server message is an unknown
//! outcome, and the call happened wholly or not at all. The round trips are
//! pinned, and those of the question a merge starts with do not grow with the
//! Branches merged before. NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`.
use crate::support;

use layerfs_content::ObjectId;
use layerfs_history::records::{
    AddLayerRequest, BranchMergeRequest, CommitMeta, CommitOutcome, CommitVia, ForkRequest,
    ForkSource, MergeCommit, MergeHead, MergeSide,
};
use layerfs_history::{
    BranchId, CommitId, CommitRecord, HistoryCatalog, HistoryError, HistoryResult, LayerId,
    LayerStackId, NodeId, Relation,
};
use layerfs_persistence::PostgresHandles;
use std::fmt::Debug;
use std::time::Duration;
use support::pg::fault_proxy::{Fault, FaultProxy};
use support::pg::{self, Schema};
use support::{name, Temp};

const BINDING: &[u8] = b"sent-ahead";
const CURSOR: [u8; 32] = [77; 32];
const SEEDS: [u64; 4] = [1, 2, 3, 4];
const STEPS: usize = 250;

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// True in `percent` of the draws.
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn one<T: Copy>(&mut self, of: &[T]) -> T {
        of[(self.next() % of.len() as u64) as usize]
    }
}

fn root_of(n: u64) -> ObjectId {
    ObjectId::for_bytes(&[b"sent-ahead/".as_slice(), &n.to_be_bytes()].concat())
}

fn branch_of(n: usize) -> BranchId {
    let mut body = [0; 16];
    body[..8].copy_from_slice(&(n as u64 + 1).to_be_bytes());
    BranchId::from_authority(body)
}

/// The two Stores of one script and what it made so far.
struct Script<'a> {
    on: [&'a dyn HistoryCatalog; 2],
    rng: Rng,
    branches: Vec<(LayerStackId, BranchId)>,
    nodes: Vec<NodeId>,
    refused: usize,
}

/// A Commit without its time, which each Store takes from its own clock.
fn timeless(mut record: CommitRecord) -> CommitRecord {
    record.meta.time_ms = 0;
    record
}

impl Script<'_> {
    /// `call` on both Stores: one answer.
    fn both<T: Debug>(
        &mut self,
        what: &str,
        call: impl Fn(&dyn HistoryCatalog) -> HistoryResult<T>,
    ) {
        let [sqlite, postgresql] = self.on.map(&call);
        assert_eq!(format!("{postgresql:?}"), format!("{sqlite:?}"), "{what}");
        self.refused += usize::from(sqlite.is_err());
    }
    fn layers(&self) -> Vec<LayerId> {
        let layer = |node: &NodeId| match node {
            NodeId::Layer(id) => Some(*id),
            NodeId::Commit(_) => None,
        };
        self.nodes.iter().filter_map(layer).collect()
    }
    fn commits(&self) -> Vec<CommitId> {
        let commit = |node: &NodeId| match node {
            NodeId::Commit(id) => Some(*id),
            NodeId::Layer(_) => None,
        };
        self.nodes.iter().filter_map(commit).collect()
    }
    /// The node side `side` is at, or now and then another.
    fn at(&mut self, stack: LayerStackId, side: MergeSide) -> NodeId {
        let stale = self.nodes.clone();
        if self.rng.chance(8) {
            return self.rng.one(&stale);
        }
        match side {
            MergeSide::Main => {
                NodeId::Layer(self.on[0].layer_stack(stack).unwrap().unwrap().head_layer)
            }
            MergeSide::Branch(id) => match self.on[0].branch(id).unwrap() {
                None => self.rng.one(&stale),
                Some(branch) => {
                    (branch.head_commit).map_or(NodeId::Layer(branch.base_layer), NodeId::Commit)
                }
            },
        }
    }
    /// A Branch identity and name: new, or now and then ones in use.
    fn new_branch(&mut self) -> (BranchId, String) {
        let taken = self.rng.chance(8);
        let id = match taken && self.rng.chance(50) {
            true => {
                let branches = self.branches.clone();
                self.rng.one(&branches).1
            }
            false => branch_of(self.branches.len()),
        };
        let number = match taken {
            true => self.rng.next() as usize % self.branches.len(),
            false => self.branches.len(),
        };
        (id, format!("b{number}"))
    }
    fn fork(&mut self) {
        let (stack, from) = {
            let branches = self.branches.clone();
            self.rng.one(&branches)
        };
        let source = if self.rng.chance(40) || self.commits().is_empty() {
            let layers = self.layers();
            ForkSource::Layer(self.rng.one(&layers))
        } else {
            let head = self.on[0].branch(from).unwrap().and_then(|b| b.head_commit);
            let commits = self.commits();
            let commit = head.filter(|_| self.rng.chance(60));
            ForkSource::Commit {
                branch: from,
                commit: commit.unwrap_or_else(|| self.rng.one(&commits)),
            }
        };
        let (branch, text) = self.new_branch();
        let request = ForkRequest {
            stack,
            branch,
            name: name(&text),
            source,
        };
        self.both("fork", |on| on.fork(&request));
        self.made(stack, branch);
    }
    fn made(&mut self, stack: LayerStackId, branch: BranchId) {
        let known = self.branches.iter().any(|(_, id)| *id == branch);
        if !known && self.on[0].branch(branch).unwrap().is_some() {
            self.branches.push((stack, branch));
        }
        self.reached(stack, branch);
    }
    /// Remembers the nodes the Branch and the project are at.
    fn reached(&mut self, stack: LayerStackId, branch: BranchId) {
        let main = self.on[0].layer_stack(stack).unwrap().unwrap().head_layer;
        let head = self.on[0].branch(branch).unwrap();
        let head = head.and_then(|b| b.head_commit).map(NodeId::Commit);
        for node in [Some(NodeId::Layer(main)), head].into_iter().flatten() {
            if !self.nodes.contains(&node) {
                self.nodes.push(node);
            }
        }
    }
    fn commit(&mut self, (stack, branch): (LayerStackId, BranchId)) {
        if self.on[0].branch(branch).unwrap().is_none() {
            return;
        }
        let candidate = root_of(self.rng.next() % 40);
        let mut request = pg::commit_request(self.on[0], branch, candidate);
        if self.rng.chance(6) {
            request.expected_head = self.rng.one(&[None, self.commits().first().copied()]);
        }
        self.both("commit", |on| {
            Ok(match on.commit_branch(&request)? {
                CommitOutcome::Committed { record, displaced } => CommitOutcome::Committed {
                    record: Box::new(timeless(*record)),
                    displaced,
                },
                other => other,
            })
        });
        self.reached(stack, branch);
    }
    fn publish(&mut self, (stack, branch): (LayerStackId, BranchId)) {
        let (layers, commits) = (self.layers(), self.commits());
        if commits.is_empty() {
            return;
        }
        let record = self.on[0].branch(branch).unwrap();
        let head = record.as_ref().and_then(|branch| branch.head_commit);
        let main = self.on[0].layer_stack(stack).unwrap().unwrap().head_layer;
        let base = record.map_or(main, |branch| branch.base_layer);
        let mut right = |percent| self.rng.chance(percent);
        let (head, main, base) = (
            head.filter(|_| right(85)),
            Some(main).filter(|_| right(90)),
            Some(base).filter(|_| right(95)),
        );
        let request = AddLayerRequest {
            stack,
            branch,
            commit: head.unwrap_or_else(|| self.rng.one(&commits)),
            expected_stack_head: main.unwrap_or_else(|| self.rng.one(&layers)),
            expected_branch_base: base.unwrap_or_else(|| self.rng.one(&layers)),
        };
        let prepared = self.rng.chance(50).then(|| root_of(self.rng.next() % 40));
        self.both("publish", |on| match prepared {
            Some(root) => on.add_layer_with_root(&request, root),
            None => on.add_layer(&request),
        });
        self.reached(stack, branch);
    }
    fn merge(&mut self, (stack, left): (LayerStackId, BranchId)) {
        let into = self.rng.chance(60);
        let branches = self.branches.clone();
        let side = |rng: &mut Rng, branch| match rng.chance(30) {
            true => MergeSide::Main,
            false => MergeSide::Branch(branch),
        };
        let left_side = match into {
            true => MergeSide::Branch(left),
            false => side(&mut self.rng, left),
        };
        let right = self.rng.one(&branches).1;
        let right_side = side(&mut self.rng, right);
        let sides = [left_side, right_side].map(|side| (side, self.at(stack, side)));
        let main = self.on[0].layer_stack(stack).unwrap().unwrap().head_layer;
        let base = match self.on[0].branch(left).unwrap() {
            Some(branch) if self.rng.chance(70) => branch.base_layer,
            _ => main,
        };
        let head = match self.rng.chance(25) {
            true => MergeHead::Node(sides[1].1),
            false => MergeHead::Commit(Box::new(MergeCommit {
                base,
                parent: match sides[0].1 {
                    NodeId::Commit(id) => Some(id),
                    NodeId::Layer(_) => None,
                },
                second_parent: sides[1].1,
                root: root_of(self.rng.next() % 40),
                meta: CommitMeta::new(CommitVia::Merge),
                time_ms: None,
            })),
        };
        let (new, text) = self.new_branch();
        let request = BranchMergeRequest {
            stack,
            branch: if into { left } else { new },
            name: name(&text),
            sides,
            head,
        };
        match into {
            true => self.both("merge into", |on| on.merge_into_branch(&request)),
            false => self.both("merge", |on| on.merge_branch(&request)),
        }
        self.made(stack, request.branch);
    }
    /// What the Stores hold for `branch` and two nodes: the lineage the
    /// writes left is what these reads walk.
    fn same(&mut self, (stack, branch): (LayerStackId, BranchId)) {
        self.both("snapshot", |on| on.branch_snapshot(branch));
        self.both("stack", |on| on.layer_stack(stack));
        let nodes = self.nodes.clone();
        let (a, b) = (self.rng.one(&nodes), self.rng.one(&nodes));
        self.both("merge base", |on| on.merge_base(a, b));
        self.both("ancestor", |on| on.is_ancestor(a, b));
        self.both("relation", |on| on.relation(a, b));
        let layers = self.layers();
        let layer = self.rng.one(&layers);
        self.both("overwritten", |on| on.overwritten(layer, 0, 50));
        if let NodeId::Commit(id) = a {
            self.both("record", |on| Ok(on.commit(id)?.map(timeless)));
            self.both("published", |on| on.published_layer(branch, id));
        }
    }
}

#[test]
fn postgresql_answers_a_script_as_sqlite() {
    let Some(url) = pg::url() else { return };
    let schema = Schema::new(url, "sent_script");
    drop(schema.create(BINDING, CURSOR));
    for seed in SEEDS {
        let temp = Temp::new("sent-ahead");
        let sqlite = support::create(&temp.join("store"));
        schema.drop_schema();
        let postgresql = schema.create(BINDING, CURSOR);
        let on: [&dyn HistoryCatalog; 2] = [&sqlite, &postgresql.history];
        let mut nodes = Vec::new();
        let mut branches = Vec::new();
        for tag in [1, 2] {
            let made = on.map(|on| pg::project(on, tag));
            assert_eq!(made[0], made[1]);
            branches.push((made[0].0, made[0].1));
            nodes.push(NodeId::Layer(made[0].2));
        }
        let rng = Rng(seed);
        let mut script = Script {
            on,
            rng,
            branches,
            nodes,
            refused: 0,
        };
        for _ in 0..STEPS {
            let branches = script.branches.clone();
            let at = script.rng.one(&branches);
            match script.rng.next() % 100 {
                0..=29 => script.commit(at),
                30..=54 => script.publish(at),
                55..=79 => script.merge(at),
                80..=96 => script.fork(),
                _ => script.both("remove", |on| on.mark_branch_removed(at.1, 1_000)),
            }
            script.same(at);
        }
        let layers = script.layers().len();
        println!(
            "seed {seed}: {} Branches, {layers} Layers, {} nodes, {} refused",
            script.branches.len(),
            script.nodes.len(),
            script.refused
        );
        assert!(
            layers > 20 && script.refused > 20,
            "the script did too little"
        );
    }
}

/// One project whose Branch `work` has a Commit: calls that each do the same
/// again and again, `n` naming what they make.
struct Repeated<'a> {
    history: &'a dyn HistoryCatalog,
    stack: LayerStackId,
    work: BranchId,
}

const CALLS: [&str; 5] = [
    "fork a Layer",
    "fork a Commit",
    "publish",
    "merge",
    "merge into",
];

impl Repeated<'_> {
    /// The call `CALLS[kind]`, prepared, and whether the Store shows it done.
    #[allow(clippy::type_complexity)]
    fn call(
        &self,
        kind: usize,
        n: usize,
    ) -> (
        Box<dyn Fn(&dyn HistoryCatalog) -> HistoryResult<()>>,
        Box<dyn Fn(&dyn HistoryCatalog) -> bool>,
    ) {
        let (stack, work) = (self.stack, self.work);
        let head = pg::commit_with(self.history, work, root_of(1000 + n as u64)).id;
        let main = self.history.layer_stack(stack).unwrap().unwrap().head_layer;
        let new = branch_of(1000 + n);
        let exists = move |on: &dyn HistoryCatalog| on.branch(new).unwrap().is_some();
        if kind < 2 {
            let request = ForkRequest {
                stack,
                branch: new,
                name: name(&format!("new-{n}")),
                source: match kind {
                    0 => ForkSource::Layer(main),
                    _ => ForkSource::Commit {
                        branch: work,
                        commit: head,
                    },
                },
            };
            return (
                Box::new(move |on| on.fork(&request).map(drop)),
                Box::new(exists),
            );
        }
        if kind == 2 {
            let request = pg::layer_request(self.history, stack, work);
            let moved = move |on: &dyn HistoryCatalog| {
                on.layer_stack(stack).unwrap().unwrap().head_layer != main
            };
            return (
                Box::new(move |on| on.add_layer(&request).map(drop)),
                Box::new(moved),
            );
        }
        let left = self.history.branch(work).unwrap().unwrap();
        let request = BranchMergeRequest {
            stack,
            branch: if kind == 3 { new } else { work },
            name: name(&format!("new-{n}")),
            sides: [
                (MergeSide::Branch(work), NodeId::Commit(head)),
                (MergeSide::Main, NodeId::Layer(main)),
            ],
            head: MergeHead::Commit(Box::new(MergeCommit {
                base: left.base_layer,
                parent: Some(head),
                second_parent: NodeId::Layer(main),
                root: root_of(1_000_000 + n as u64),
                meta: CommitMeta::new(CommitVia::Merge),
                time_ms: None,
            })),
        };
        if kind == 3 {
            return (
                Box::new(move |on| on.merge_branch(&request).map(drop)),
                Box::new(exists),
            );
        }
        let moved = move |on: &dyn HistoryCatalog| {
            on.branch(work).unwrap().unwrap().head_commit != Some(head)
        };
        (
            Box::new(move |on| on.merge_into_branch(&request).map(drop)),
            Box::new(moved),
        )
    }
}

fn repeated(handles: &PostgresHandles) -> Repeated<'_> {
    let (stack, work, _) = pg::project(&handles.history, 1);
    Repeated {
        history: &handles.history,
        stack,
        work,
    }
}

#[test]
fn postgresql_round_trips_of_warm_calls() {
    let Some(url) = pg::url() else { return };
    let schema = Schema::new(url, "sent_trips");
    let handles = schema.create(BINDING, CURSOR);
    let calls = repeated(&handles);
    let mut seen = Vec::new();
    for (kind, name) in CALLS.into_iter().enumerate() {
        let mut cost = [0; 2];
        for turn in 0..3 {
            let (call, done) = calls.call(kind, kind * 3 + turn);
            let before = handles.diagnostics().unwrap();
            call(&handles.history).unwrap();
            let work = handles.diagnostics().unwrap().since(&before);
            cost = [work.round_trips, work.statements];
            assert!(done(&handles.history));
        }
        seen.push((name, cost));
    }
    println!("SENT_AHEAD (call, [round trips, statements]) {seen:?}");
    assert_eq!(
        seen,
        [
            (CALLS[0], [4, 9]),
            (CALLS[1], [4, 12]),
            (CALLS[2], [8, 24]),
            (CALLS[3], [6, 15]),
            (CALLS[4], [6, 13]),
        ]
    );
}

/// Merges `merged` Branches into `work`, one after the other, each forked at
/// its first Commit with a Commit of its own; the Branches' Commits.
fn merge_many(calls: &Repeated<'_>, first: CommitId, merged: usize) -> Vec<CommitId> {
    let (history, stack, work) = (calls.history, calls.stack, calls.work);
    let mut commits = Vec::new();
    for n in 0..merged {
        let own = fork_with_commit(calls, first, n);
        let left = history.branch(work).unwrap().unwrap();
        let head = left.head_commit.unwrap();
        let request = BranchMergeRequest {
            stack,
            branch: work,
            name: name("work"),
            sides: [
                (MergeSide::Branch(work), NodeId::Commit(head)),
                (MergeSide::Branch(branch_of(n)), NodeId::Commit(own)),
            ],
            head: MergeHead::Commit(Box::new(MergeCommit {
                base: left.base_layer,
                parent: Some(head),
                second_parent: NodeId::Commit(own),
                root: root_of(2_000_000 + n as u64),
                meta: CommitMeta::new(CommitVia::Merge),
                time_ms: None,
            })),
        };
        history.merge_into_branch(&request).unwrap();
        commits.push(own);
    }
    commits
}

/// Branch `n`, forked from `work` at `at`, and a Commit on it.
fn fork_with_commit(calls: &Repeated<'_>, at: CommitId, n: usize) -> CommitId {
    let request = ForkRequest {
        stack: calls.stack,
        branch: branch_of(n),
        name: name(&format!("b{n}")),
        source: ForkSource::Commit {
            branch: calls.work,
            commit: at,
        },
    };
    calls.history.fork(&request).unwrap();
    pg::commit_with(calls.history, branch_of(n), root_of(1_000 + n as u64)).id
}

/// How a merge's sides stand to each other: when one holds the other, the
/// same few round trips however many Branches it merged before. Only a merge
/// base goes through what the sides merged.
#[test]
fn postgresql_round_trips_of_a_relation() {
    let Some(url) = pg::url() else { return };
    let schema = Schema::new(url, "sent_relation");
    let mut seen = Vec::new();
    for merged in [0, 3, 30] {
        schema.drop_schema();
        let handles = schema.create(BINDING, CURSOR);
        let calls = repeated(&handles);
        let (history, work) = (calls.history, calls.work);
        let main = history.layer_stack(calls.stack).unwrap().unwrap();
        let first = pg::commit_with(history, work, root_of(1)).id;
        let own = merge_many(&calls, first, merged);
        let head = pg::commit_with(history, work, root_of(2)).id;
        let apart = fork_with_commit(&calls, first, 100);
        let cost = |left: NodeId, right: NodeId, want: fn(&Relation) -> bool| {
            let mut trips = 0;
            for _ in 0..2 {
                let before = handles.diagnostics().unwrap();
                let relation = history.relation(left, right).unwrap();
                trips = handles.diagnostics().unwrap().since(&before).round_trips;
                assert!(want(&relation), "{left:?} {right:?}: {relation:?}");
            }
            trips
        };
        let (layer, first) = (NodeId::Layer(main.head_layer), NodeId::Commit(first));
        let (head, apart) = (NodeId::Commit(head), NodeId::Commit(apart));
        let right = |relation: &Relation| matches!(relation, Relation::RightHolds);
        let left = |relation: &Relation| matches!(relation, Relation::LeftHolds);
        let neither = |relation: &Relation| matches!(relation, Relation::Diverged(Some(_)));
        let last = own
            .last()
            .map(|own| cost(NodeId::Commit(*own), head, right));
        seen.push((
            merged,
            [cost(layer, head, right), cost(head, layer, left)],
            [cost(first, head, right), cost(head, first, left)],
            last,
            cost(apart, head, neither),
        ));
    }
    println!("RELATION (merged, a Layer, its own Commit, the last merged, apart) {seen:?}");
    assert_eq!(
        seen,
        [
            (0, [4, 3], [6, 3], None, 12),
            (3, [4, 3], [10, 8], Some(13), 19),
            (30, [4, 3], [10, 8], Some(13), 73),
        ]
    );
}

#[test]
fn postgresql_a_refusal_in_the_middle_of_a_message_is_the_calls_own() {
    let Some(url) = pg::url() else { return };
    let schema = Schema::new(url, "sent_refused");
    let handles = schema.create(BINDING, CURSOR);
    let calls = repeated(&handles);
    let mut admin = schema.admin();
    admin
        .batch_execute(
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'refused' USING ERRCODE = '23514'; END $$",
        )
        .unwrap();
    // The table a statement of the call's last messages writes.
    let tables = [
        "branch",
        "branch",
        "layer_lineage",
        "commit_lineage",
        "branch",
    ];
    for (kind, table) in tables.into_iter().enumerate() {
        let (call, done) = calls.call(kind, kind);
        let before = pg::counts(&mut admin);
        admin
            .batch_execute(&format!(
                "CREATE TRIGGER refuse BEFORE INSERT OR UPDATE ON {table} \
                 FOR EACH ROW EXECUTE FUNCTION refuse()"
            ))
            .unwrap();
        let refused = call(&handles.history);
        assert!(
            !matches!(refused, Ok(()) | Err(HistoryError::UnknownOutcome)),
            "{}: {refused:?}",
            CALLS[kind]
        );
        assert!(!done(&handles.history), "{}", CALLS[kind]);
        assert_eq!(pg::counts(&mut admin), before, "{}", CALLS[kind]);
        admin
            .batch_execute(&format!("DROP TRIGGER refuse ON {table}"))
            .unwrap();
        call(&handles.history).unwrap();
        assert!(done(&handles.history), "{}", CALLS[kind]);
    }
}

#[test]
fn postgresql_a_connection_cut_at_any_message_is_an_unknown_outcome() {
    let Some(url) = pg::url() else { return };
    let schema = Schema::new(url.clone(), "sent_cut");
    let handles = schema.create(BINDING, CURSOR);
    let calls = repeated(&handles);
    let (proxy, proxied) = FaultProxy::start(&url);
    let mut selection = schema.selection();
    selection.url = proxied;
    let mut n = 0;
    let mut turns = 0;
    for (kind, name) in CALLS.into_iter().enumerate() {
        // The messages of the call on a session that has its statements.
        let mut seen = 0;
        for at in 0.. {
            if at > seen {
                break;
            }
            let through = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
            n += 1;
            let (call, done) = calls.call(kind, n);
            let fault = match at % 2 {
                0 => Fault::Drop,
                _ => Fault::HoldKill,
            };
            proxy.arm((at > 0).then_some((at, fault)));
            let answer = call(&through.history);
            let window = proxy.disarm();
            let what = format!("{name} cut at {at} of {seen}: {answer:?}");
            match &answer {
                Ok(()) => assert!(done(&handles.history), "{what}"),
                Err(HistoryError::UnknownOutcome) => {}
                Err(_) => panic!("{what}"),
            }
            if at == 0 {
                answer.unwrap();
                seen = window.seen;
            } else {
                turns += 1;
            }
            // Whatever happened, the next call finds a whole Store.
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    println!("SENT_AHEAD cut {turns} times");
}
