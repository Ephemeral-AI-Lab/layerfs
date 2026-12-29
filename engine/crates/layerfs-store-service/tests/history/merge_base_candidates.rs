//! layerfs-project#243: the merge base of two Branches that share many
//! mutually unreachable merge ancestors costs SQL statements linear in their
//! number, not quadratic. Shapes built through the catalog on the genesis
//! Layer, `n` side Commits each on its own Branch, merged in turn by both
//! `left` and `right`:
//! (a) independent: every side Commit is a maximal common ancestor (a
//!     criss-cross of `n`);
//! (b) dominated: side Commit `i` merges side Commit `i - 1`, so the last
//!     one holds the others and is the only maximal one.
//! (c) random merge graphs with many shared merge ancestors and a few
//!     publishes.
//! Every answer equals the whole-history reference walk's
//! (`ancestry_oracle`), which keeps the #353 rank among maximal ones. The
//! lineage statements are the same on SQLite and PostgreSQL (one statement
//! per lookup), so the SQLite count is the count.
use crate::ancestry_oracle::{reference_merge_base, Whole};
use crate::support;

use layerfs_content::ObjectId;
use layerfs_history::records::{
    AddLayerOutcome, AddLayerRequest, CommitMeta, CommitOutcome, CommitRequest, CommitVia,
    ForkRequest, ForkSource,
};
use layerfs_history::{BranchId, CommitId, HistoryName, LayerId, LayerStackId, NodeId};
use std::fs;
use support::{write, Fixture, Work};

const STACK: [u8; 16] = [23; 16];
const COUNTS: [usize; 3] = [8, 16, 32];

fn stack() -> LayerStackId {
    LayerStackId::from_authority(STACK)
}

fn id(name: &str) -> BranchId {
    BranchId::named(stack(), &HistoryName::new(name).unwrap())
}

fn head(fixture: &Fixture, name: &str) -> NodeId {
    let branch = fixture
        .service
        .store
        .history()
        .branch(id(name))
        .unwrap()
        .unwrap();
    branch
        .head_commit
        .map_or(NodeId::Layer(branch.base_layer), NodeId::Commit)
}

fn root_of(fixture: &Fixture, node: NodeId) -> ObjectId {
    let history = fixture.service.store.history();
    match node {
        NodeId::Commit(commit) => history.commit(commit).unwrap().unwrap().root,
        NodeId::Layer(layer) => history.layer(layer).unwrap().unwrap().root,
    }
}

fn fixture(label: &str) -> (Fixture, [ObjectId; 2], LayerId) {
    let fixture = Fixture::new(label, |source| {
        fs::create_dir(source.join("lane")).unwrap();
        fs::write(source.join("lane/seed.txt"), b"seed\n").unwrap();
        2
    });
    let genesis = fixture
        .service
        .store
        .history()
        .layer_stack(stack())
        .unwrap()
        .unwrap()
        .head_layer;
    // Real roots from SDK writes on a side Branch.
    fixture.fork("roots");
    let roots = ["a\n", "b\n"].map(|content| {
        fixture.apply("roots", vec![write("/lane/roots.txt", content)]);
        root_of(&fixture, head(&fixture, "roots"))
    });
    (fixture, roots, genesis)
}

fn fork(fixture: &Fixture, name: &str, source: ForkSource) {
    fixture
        .service
        .store
        .history()
        .fork(&ForkRequest {
            stack: stack(),
            branch: id(name),
            name: HistoryName::new(name).unwrap(),
            source,
        })
        .unwrap();
}

/// One catalog Commit on the Branch's head, merging `second` when given; its
/// root is whichever of `roots` the head does not have, so it is a change.
fn commit(fixture: &Fixture, name: &str, roots: [ObjectId; 2], second: Option<NodeId>) -> CommitId {
    let history = fixture.service.store.history();
    let branch = history.branch(id(name)).unwrap().unwrap();
    let layers = history.layer_stack(stack()).unwrap().unwrap();
    let current = root_of(fixture, head(fixture, name));
    let root = if current == roots[0] {
        roots[1]
    } else {
        roots[0]
    };
    let outcome = history
        .commit_branch(&CommitRequest {
            branch: branch.id,
            expected_head: branch.head_commit,
            expected_base: branch.base_layer,
            expected_root: current,
            candidate_root: root,
            profile: layers.profile,
            scope: layers.scope,
            second_parent: second,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        })
        .unwrap();
    let CommitOutcome::Committed { record, .. } = outcome else {
        panic!("{name}: {outcome:?}");
    };
    record.id
}

/// Publishes the Branch; false when that publishes nothing (its head has the
/// stack head's root, or is already published).
fn publish(fixture: &Fixture, name: &str) -> bool {
    let history = fixture.service.store.history();
    let branch = history.branch(id(name)).unwrap().unwrap();
    let outcome = history
        .add_layer(&AddLayerRequest {
            stack: stack(),
            branch: branch.id,
            commit: branch.head_commit.unwrap(),
            expected_stack_head: history.layer_stack(stack()).unwrap().unwrap().head_layer,
            expected_branch_base: branch.base_layer,
        })
        .unwrap();
    match outcome {
        AddLayerOutcome::Added { .. } => true,
        AddLayerOutcome::NoChanges { .. } | AddLayerOutcome::UpToDate { .. } => false,
    }
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Independent,
    Dominated,
}

/// Builds `shape` with `n` side Commits and measures one merge base of the
/// two heads; returns its work and the number of maximal common ancestors.
fn measure(
    fixture: &Fixture,
    roots: [ObjectId; 2],
    genesis: LayerId,
    shape: Shape,
    n: usize,
) -> (Work, usize) {
    let tag = format!("{shape:?}{n}").to_lowercase();
    let mut sides: Vec<CommitId> = Vec::new();
    for i in 0..n {
        let name = format!("{tag}-s{i}");
        fork(fixture, &name, ForkSource::Layer(genesis));
        let second = match shape {
            Shape::Dominated if i > 0 => Some(NodeId::Commit(sides[i - 1])),
            _ => None,
        };
        sides.push(commit(fixture, &name, roots, second));
    }
    let mut heads = Vec::new();
    for side in ["left", "right"] {
        let name = format!("{tag}-{side}");
        fork(fixture, &name, ForkSource::Layer(genesis));
        commit(fixture, &name, roots, None);
        for merged in &sides {
            commit(fixture, &name, roots, Some(NodeId::Commit(*merged)));
        }
        heads.push(head(fixture, &name));
    }
    let history = fixture.service.store.history();
    let before = fixture.work();
    let base = history.merge_base(heads[0], heads[1]).unwrap();
    let work = fixture.since(before);
    let (want, maximal) = reference_merge_base(&Whole::new(history), heads[0], heads[1]);
    assert_eq!(base, want, "{tag}: merge base");
    let last = NodeId::Commit(*sides.last().unwrap());
    match shape {
        Shape::Independent => assert_eq!(maximal, n, "{tag}"),
        Shape::Dominated => {
            assert_eq!(maximal, 1, "{tag}");
            assert_eq!(base, Some(last), "{tag}");
        }
    }
    (work, maximal)
}

fn shape(shape: Shape) {
    let (fixture, roots, genesis) = fixture(&format!("merge-base-243-{shape:?}"));
    let works: Vec<(usize, Work)> = COUNTS
        .iter()
        .map(|&n| (n, measure(&fixture, roots, genesis, shape, n).0))
        .collect();
    let statements: Vec<u64> = works.iter().map(|(_, work)| work.statements).collect();
    println!("MERGE_BASE_243 shape={shape:?} candidates={COUNTS:?} statements={statements:?} work={works:?}");
    // Linear in the candidates: doubling them from 16 to 32 adds at most
    // twice what doubling from 8 to 16 added (quadratic work adds four
    // times), and each candidate costs a bounded number of statements.
    let (s8, s16, s32) = (statements[0], statements[1], statements[2]);
    assert!(
        s32 - s16 <= 2 * (s16 - s8),
        "{shape:?} statements grow faster than the candidates: {statements:?}"
    );
    assert!(
        s32 <= 16 * 32,
        "{shape:?}: more than 16 statements per candidate: {statements:?}"
    );
    fixture.cleanup();
}

#[test]
fn a_independent_candidates() {
    shape(Shape::Independent);
}

#[test]
fn b_dominated_candidates() {
    shape(Shape::Dominated);
}

/// A small deterministic generator (no test dependency).
struct Lcg(u64);
impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) % n as u64) as usize
    }
}

#[test]
fn c_random_merge_graphs_equal_the_reference() {
    for seed in crate::turn::this_turn("merge graphs", [243u64, 11, 2026]) {
        random_graph(seed);
    }
}

/// Branches forked from the newest Layer or from another Branch's head,
/// Commits that merge any earlier Commit, and some publishes: many pairs
/// share several mutually unreachable merge ancestors.
fn random_graph(seed: u64) {
    let (fixture, roots, _) = fixture(&format!("merge-base-243-random-{seed}"));
    let history = fixture.service.store.history();
    let mut rng = Lcg(seed);
    let mut branches: Vec<String> = Vec::new();
    let mut commits: Vec<CommitId> = Vec::new();
    let mut publishes = 0;
    for step in 0..140 {
        let roll = rng.below(100);
        if branches.len() < 3 || roll < 15 {
            let name = format!("r{step:03}");
            let headed: Vec<&String> = branches
                .iter()
                .filter(|b| matches!(head(&fixture, b), NodeId::Commit(_)))
                .collect();
            let source = if !headed.is_empty() && rng.below(3) == 0 {
                let from = headed[rng.below(headed.len())];
                let NodeId::Commit(commit) = head(&fixture, from) else {
                    unreachable!()
                };
                ForkSource::Commit {
                    branch: id(from),
                    commit,
                }
            } else {
                ForkSource::Layer(history.layer_stack(stack()).unwrap().unwrap().head_layer)
            };
            fork(&fixture, &name, source);
            branches.push(name);
        } else if roll < 93 || commits.is_empty() {
            let branch = branches[rng.below(branches.len())].clone();
            let second = (!commits.is_empty() && rng.below(2) == 0)
                .then(|| NodeId::Commit(commits[rng.below(commits.len())]));
            commits.push(commit(&fixture, &branch, roots, second));
        } else {
            let headed: Vec<&String> = branches
                .iter()
                .filter(|b| matches!(head(&fixture, b), NodeId::Commit(_)))
                .collect();
            if headed.is_empty() {
                continue;
            }
            // A head with the stack head's root publishes nothing: try the
            // next one.
            let first = rng.below(headed.len());
            let headed: Vec<String> = headed.into_iter().cloned().collect();
            publishes += usize::from(
                (0..headed.len()).any(|i| publish(&fixture, &headed[(first + i) % headed.len()])),
            );
        }
    }
    let mut nodes: Vec<NodeId> = commits.iter().copied().map(NodeId::Commit).collect();
    let mut layer = Some(history.layer_stack(stack()).unwrap().unwrap().head_layer);
    while let Some(id) = layer {
        nodes.push(NodeId::Layer(id));
        layer = history.layer(id).unwrap().unwrap().parent;
    }
    let whole = Whole::new(history);
    let (mut criss_cross, mut widest, mut commit_bases) = (0, 0, 0);
    for _ in 0..400 {
        let (a, b) = (nodes[rng.below(nodes.len())], nodes[rng.below(nodes.len())]);
        let base = history.merge_base(a, b).unwrap();
        let (want, maximal) = reference_merge_base(&whole, a, b);
        assert_eq!(base, want, "seed {seed}: merge_base({a:?}, {b:?})");
        criss_cross += usize::from(maximal > 1);
        widest = widest.max(maximal);
        commit_bases += usize::from(matches!(base, Some(NodeId::Commit(_))));
    }
    println!(
        "MERGE_BASE_243 random seed={seed} commits={} nodes={} criss_cross={criss_cross} widest={widest} commit_bases={commit_bases} publishes={publishes}",
        commits.len(),
        nodes.len()
    );
    assert!(criss_cross > 20 && widest >= 3 && commit_bases > 100 && publishes > 2);
    fixture.cleanup();
}
