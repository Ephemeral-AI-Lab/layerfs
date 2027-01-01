//! #818 H4: `first_parent_window` answers what its default loop reads, one
//! Commit and one serial at a time, on random histories with forks from
//! the middle of a run, merges, publications (Layer boundaries) and removed
//! Branches. SQLite runs the default itself; PostgreSQL answers in one
//! statement. The PostgreSQL half reports NOT_RUN without
//! `LAYERFS_TEST_POSTGRES_URL`.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use crate::support;

use layerfs_content::ObjectId;
use layerfs_history::catalog::first_parent_window_serial;
use layerfs_history::records::{CommitOutcome, ForkRequest, ForkSource};
use layerfs_history::{
    BranchId, CommitId, HistoryCatalog, HistoryCatalogConfig, LayerId, NodeId, Publication,
};

const BINDING: &[u8] = b"first-parent-window";
const CURSOR: [u8; 32] = [53; 32];

/// The window sizes compared, the store service's among them.
const COUNTS: [usize; 6] = [0, 1, 3, 16, 32, 400];

/// A small deterministic generator.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// What one random history did, so the test knows it covered each shape.
#[derive(Default, Debug)]
struct Shapes {
    commits: Vec<CommitId>,
    mid_forks: usize,
    merges: usize,
    publishes: usize,
    removals: usize,
}

fn branch(n: u16) -> BranchId {
    let mut body = [0x40; 16];
    body[..2].copy_from_slice(&n.to_be_bytes());
    BranchId::from_authority(body)
}

/// A history of `steps` random operations on project 1.
fn history_of(history: &dyn HistoryCatalog, seed: u64, steps: usize) -> Shapes {
    let mut random = Random(seed);
    let (stack, work, _) = support::pg::project(history, 1);
    let mut active = vec![work];
    let mut shapes = Shapes::default();
    let mut roots = 0u64;
    let mut names = 0u16;
    for _ in 0..steps {
        let at = random.below(active.len());
        let on = active[at];
        let record = history.branch(on).unwrap().expect("an active Branch");
        match random.below(10) {
            // A fork from the head or an older Commit of the Branch.
            0 | 1 => {
                let mut source = record.head_commit;
                let back = random.below(4);
                for _ in 0..back {
                    let older = source.and_then(|id| history.commit(id).unwrap().unwrap().parent);
                    if older.is_none() {
                        break;
                    }
                    shapes.mid_forks += 1;
                    source = older;
                }
                names += 1;
                let new = branch(names);
                history
                    .fork(&ForkRequest {
                        stack,
                        branch: new,
                        name: support::name(&format!("b{names}")),
                        source: match source {
                            Some(commit) => ForkSource::Commit { branch: on, commit },
                            None => ForkSource::Layer(record.base_layer),
                        },
                    })
                    .unwrap();
                active.push(new);
            }
            // A publication, where the Branch is on the stack's head.
            2 => {
                let head = history.layer_stack(stack).unwrap().unwrap().head_layer;
                if record.head_commit.is_some() && record.base_layer == head {
                    support::pg::publish(history, stack, on);
                    shapes.publishes += 1;
                }
            }
            // A removed Branch (never the last one).
            3 if active.len() > 1 => {
                history.mark_branch_removed(on, 1_000).unwrap();
                active.remove(at);
                shapes.removals += 1;
            }
            // A Commit, a merge one time in four.
            _ => {
                roots += 1;
                let candidate =
                    ObjectId::for_bytes(&[b"fpw/".as_slice(), &roots.to_be_bytes()].concat());
                let mut request = support::pg::commit_request(history, on, candidate);
                if roots % 3 != 0 {
                    request.meta.message = Some(format!("change {roots}"));
                }
                if !shapes.commits.is_empty() && random.below(4) == 0 {
                    let other = shapes.commits[random.below(shapes.commits.len())];
                    if Some(other) != record.head_commit {
                        request.second_parent = Some(NodeId::Commit(other));
                        shapes.merges += 1;
                    }
                }
                match history.commit_branch(&request).unwrap() {
                    CommitOutcome::Committed { record, .. } => shapes.commits.push(record.id),
                    other => panic!("commit: {other:?}"),
                }
            }
        }
    }
    shapes
}

/// `publications` answers what one read each of a Layer, of the Branch it came
/// from and of the Commit it published answers, from every Layer of main; a
/// missing one has none. SQLite answers none at all.
fn check_publications(history: &dyn HistoryCatalog, shapes: &Shapes, windows: bool) {
    let stack = history.commit(shapes.commits[0]).unwrap().unwrap().stack;
    let main = history.layer_stack(stack).unwrap().unwrap().head_layer;
    let one_by_one = |head: LayerId, count: usize| {
        let (mut rows, mut next) = (Vec::new(), Some(head));
        while let Some(id) = next.filter(|_| rows.len() < count) {
            let record = history.layer(id).unwrap().expect("a Layer of main");
            next = record.parent;
            let branch = (record.source_branch).and_then(|id| history.branch_any(id).unwrap());
            let commit = (record.source_commit).and_then(|id| history.commit(id).unwrap());
            rows.push(Publication {
                branch: branch.map(|branch| branch.name),
                message: commit.and_then(|commit| commit.meta.message),
                record,
            });
        }
        rows
    };
    let all = one_by_one(main, usize::MAX);
    assert_eq!(
        all.len(),
        shapes.publishes + 1,
        "each publication is listed"
    );
    let gone = |publication: &Publication| {
        let from = publication.record.source_branch;
        from.is_some_and(|id| history.branch(id).unwrap().is_none())
    };
    let removed = all.iter().filter(|publication| gone(publication)).count();
    let named = all
        .iter()
        .filter(|publication| publication.message.is_some());
    assert!(
        removed > 0 && named.count() > 0,
        "{removed} removed Branches"
    );
    for head in all.iter().map(|publication| publication.record.id) {
        for count in COUNTS {
            let window = history.publications(head, count).unwrap();
            let window: Vec<_> = window.into_iter().map(Result::unwrap).collect();
            let expected = if windows {
                one_by_one(head, count)
            } else {
                Vec::new()
            };
            assert_eq!(window, expected, "{head} count {count}");
        }
    }
    let mut absent = [0x5a; 33];
    absent[0] = 0x32;
    let absent = LayerId::from_bytes(absent).expect("a Layer id");
    assert!(history.publications(absent, 16).unwrap().is_empty());
}

/// Every Commit's windows equal the default's, and a missing Commit's
/// window is empty.
fn check(history: &dyn HistoryCatalog, shapes: &Shapes) {
    assert!(
        shapes.mid_forks > 0 && shapes.merges > 0 && shapes.publishes > 0 && shapes.removals > 0,
        "every shape is covered: {shapes:?}"
    );
    let mut longest = 0;
    for &id in &shapes.commits {
        for count in COUNTS {
            let window = history.first_parent_window(id, count).expect("window");
            let serial = first_parent_window_serial(history, id, count).expect("default");
            assert_eq!(window, serial, "{id} count {count}");
            assert!(window.len() <= count);
            longest = longest.max(window.len());
        }
    }
    assert!(longest > 16, "a window crosses runs: {longest}");
    let mut absent = [0x5a; 33];
    absent[0] = 0x12;
    let absent = CommitId::from_bytes(absent).expect("a Commit id");
    assert!(history.first_parent_window(absent, 16).unwrap().is_empty());
    use layerfs_history::error::{HistoryError, Missing};
    let first = shapes.commits[0];
    assert_eq!(
        history.branch_window(first, 10, NodeId::Commit(absent)),
        Err(HistoryError::Missing(Missing::Commit))
    );
    // Publication heights are comparable only within a single project.
    let (stack_a, a, _) = support::pg::project(history, 2);
    let (stack_b, b, _) = support::pg::project(history, 3);
    let left = support::pg::commit(history, a, 91).id;
    // An unreadable row behind an inherited row is never visited, even
    // when probing its lineage would fail too.
    let second = support::pg::commit(history, a, 93).id;
    let mut rows = history.first_parent_window(second, 2).unwrap();
    rows[1] = Err(HistoryError::Integrity("Commit row"));
    let inherited = support::pg::publish(history, stack_a, a);
    let trimmed = layerfs_history::catalog::listing::BranchWindow::trim(
        rows,
        second,
        NodeId::Layer(inherited.id),
        |id| {
            if id == left {
                return Err(HistoryError::Missing(Missing::Commit));
            }
            history.is_ancestor(NodeId::Commit(id), NodeId::Layer(inherited.id))
        },
    )
    .unwrap();
    assert!(trimmed.rows.is_empty() && trimmed.reached_fork);
    let right = support::pg::commit(history, b, 92).id;
    let other = support::pg::publish(history, stack_b, b);
    for fork in [NodeId::Layer(other.id), NodeId::Commit(right)] {
        let window = history.branch_window(left, 16, fork).unwrap();
        assert!(!window.reached_fork);
        assert_eq!(window.rows, history.first_parent_window(left, 16).unwrap());
    }
    for (head, target) in [(first, absent), (absent, first), (absent, absent)] {
        assert_eq!(
            history.on_first_parent_chain(head, target),
            Err(HistoryError::Missing(Missing::Commit))
        );
    }

    // Compare run jumps and the inherited suffix with independent, serial
    // walks. The random histories contain both merged and published sides.
    let stack = history.commit(first).unwrap().unwrap().stack;
    let layer = history.layer_stack(stack).unwrap().unwrap().head_layer;
    for &head in shapes.commits.iter().rev().step_by(9) {
        let chain = first_parent_window_serial(history, head, shapes.commits.len()).unwrap();
        let ids: Vec<_> = chain
            .iter()
            .map(|row| row.as_ref().unwrap().record.id)
            .collect();
        for &target in shapes.commits.iter().step_by(11).chain([&head]) {
            assert_eq!(
                history.on_first_parent_chain(head, target).unwrap(),
                ids.contains(&target)
            );
        }
        let forks = shapes
            .commits
            .iter()
            .step_by(13)
            .copied()
            .map(NodeId::Commit)
            .chain([NodeId::Layer(layer), NodeId::Commit(head)]);
        for fork in forks {
            let held = ids
                .iter()
                .position(|&id| history.is_ancestor(NodeId::Commit(id), fork).unwrap());
            let window = history.branch_window(head, 128, fork).unwrap();
            assert_eq!(window.reached_fork, held.is_some_and(|n| n < 128));
            assert_eq!(
                window.rows,
                chain[..held.unwrap_or(chain.len()).min(128)],
                "{head} fork {fork:?}"
            );
        }
    }
}

#[test]
fn sqlite_window_equals_the_default() {
    let temp = support::Temp::new("fpw");
    let history = support::sqlite::create(
        &temp.join("store.sqlite"),
        &HistoryCatalogConfig {
            cursor_key: CURSOR,
            binding_key: BINDING.to_vec(),
            incarnation: 3,
        },
    )
    .expect("catalog");
    let shapes = history_of(&history, 0x9e37_79b9_7f4a_7c15, 160);
    check(&history, &shapes);
    check_publications(&history, &shapes, false);
}

#[test]
fn postgresql_window_equals_the_default() {
    let Some(url) = support::pg::url() else {
        return;
    };
    for (n, seed) in [0x9e37_79b9_7f4a_7c15u64, 0x2545_f491_4f6c_dd1d]
        .into_iter()
        .enumerate()
    {
        let schema = support::pg::Schema::new(url.clone(), &format!("fpw{n}"));
        let handles = schema.create(BINDING, CURSOR);
        let shapes = history_of(&handles.history, seed, 160);
        check(&handles.history, &shapes);
        check_publications(&handles.history, &shapes, true);
    }
}
