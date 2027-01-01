//! #41 T3: `branch.remove` markers, visibility, typed `NameTaken` and the
//! project epoch on SQLite. The catalog fixture uses only the public
//! `HistoryCatalog` methods.
use crate::support;

use layerfs_history::error::{HolderKind, HolderState, Missing, NameSource};
use layerfs_history::records::{
    CommitHistoryRequest, CommitMeta, CommitOutcome, CommitRequest, CommitVia, ForkRequest,
    ForkSource, Page, StackInitialization,
};
use layerfs_history::{
    BranchId, HistoryCatalog, HistoryCatalogConfig, HistoryError, NamedSnapshot,
};
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use support::{branch_id, name, root, stack, Temp};

const BINDING: &[u8] = b"branch-removal";
const CURSOR: [u8; 32] = [37; 32];

fn config(path: &std::path::Path) -> PersistenceConfig {
    PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

fn catalog(temp: &Temp) -> layerfs_persistence::HistoryProvider {
    support::sqlite::create(
        &temp.join("store.sqlite"),
        &HistoryCatalogConfig {
            cursor_key: CURSOR,
            binding_key: BINDING.to_vec(),
            incarnation: 3,
        },
    )
    .expect("catalog")
}

fn writable(path: &std::path::Path) -> layerfs_persistence::HistoryProvider {
    SqliteHandles::open_writable(config(path), BINDING, CURSOR)
        .expect("writable catalog")
        .history
}

/// Project `text` with one Branch `work` and no Commit.
fn project(history: &dyn HistoryCatalog, text: &str) -> (BranchId, layerfs_history::LayerId) {
    let record = history
        .initialize_layerstack(&StackInitialization {
            logical: 1,
            stack: stack(1),
            name: name(text),
            scope: root(200),
            profile: root(201),
            genesis_root: root(1),
        })
        .unwrap();
    let branch = branch_id(1);
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch,
            name: name("work"),
            source: ForkSource::Layer(record.head_layer),
        })
        .unwrap();
    (branch, record.head_layer)
}

#[test]
fn a_removed_branch_is_hidden_and_the_epoch_bumps_once() {
    let temp = Temp::new("branch-removal");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (branch, genesis) = project(&history, "proj");
    // One retained Commit, so visibility cannot be confused with collection.
    let current = history.branch(branch).unwrap().unwrap().base_layer;
    let current = history.layer(current).unwrap().unwrap().root;
    let record = history.branch(branch).unwrap().unwrap();
    let outcome = history
        .commit_branch(&CommitRequest {
            branch,
            expected_head: record.head_commit,
            expected_base: record.base_layer,
            expected_root: current,
            candidate_root: root(9),
            profile: root(201),
            scope: root(200),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        })
        .unwrap();
    let CommitOutcome::Committed { record, .. } = outcome else {
        panic!("{outcome:?}");
    };
    let commit = record.id;

    history.mark_branch_removed(branch, 1_000).unwrap();

    // Every Branch resolution and listing hides it.
    assert!(history.branch(branch).unwrap().is_none());
    assert!(history
        .branch_named(stack(1), &name("work"))
        .unwrap()
        .is_none());
    assert!(history.branch_snapshot(branch).unwrap().is_none());
    assert!(matches!(
        history
            .branch_snapshot_named(&name("proj"), &name("work"))
            .unwrap(),
        NamedSnapshot::NoBranch
    ));
    let page = history
        .branches(
            stack(1),
            &Page {
                cursor: None,
                limit: 16,
            },
        )
        .unwrap();
    assert!(page.records.is_empty(), "{:?}", page.records);

    // The retained Commit still reads by identity; the retired Branch's own
    // history is hidden with the Branch.
    assert!(history.commit(commit).unwrap().is_some());
    assert!(matches!(
        history.commit_history(&CommitHistoryRequest {
            branch,
            start: None,
            cursor: None,
            limit: 16,
        }),
        Err(HistoryError::Missing(Missing::Branch))
    ));

    // A repeat is `NoSuchBranch`, not a second marker.
    assert!(matches!(
        history.mark_branch_removed(branch, 1_001),
        Err(HistoryError::Missing(Missing::Branch))
    ));

    // A Branch the marker retired no longer starts a fork, even from the
    // Commit it retained: the re-read inside the transaction is the
    // marker-filtered lookup, so the removal that landed first cannot be
    // outlived by a fork it never admitted.
    assert!(matches!(
        history.fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(3),
            name: name("from-commit"),
            source: ForkSource::Commit { branch, commit },
        }),
        Err(HistoryError::Missing(Missing::Branch))
    ));
    assert!(history.branch(branch_id(3)).unwrap().is_none());

    // The name is still owned by the retired row, with a typed holder.
    let refusal = history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(2),
            name: name("work"),
            source: ForkSource::Layer(genesis),
        })
        .unwrap_err();
    let HistoryError::NameTaken(state) = refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.holder.kind, HolderKind::Branch);
    assert_eq!(state.holder.name, "work");
    assert_eq!(state.holder.state, HolderState::Retired);
    assert_eq!(state.source, NameSource::Store);

    // The marker transaction bumped the epoch exactly once.
    drop(history);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let epoch: i64 = connection
        .query_row(
            "SELECT epoch FROM project_epoch WHERE layer_stack_id = ?1",
            [stack(1).as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(epoch, 1);
}

#[test]
fn a_live_holder_is_reported_for_branch_and_project_names() {
    let temp = Temp::new("branch-name-taken");
    let history = catalog(&temp);
    let (_, genesis) = project(&history, "proj");

    let refusal = history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(2),
            name: name("work"),
            source: ForkSource::Layer(genesis),
        })
        .unwrap_err();
    let HistoryError::NameTaken(state) = refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.holder.kind, HolderKind::Branch);
    assert_eq!(state.holder.state, HolderState::Live);
    assert_eq!(state.source, NameSource::Store);

    let refusal = history
        .initialize_layerstack(&StackInitialization {
            logical: 1,
            stack: stack(2),
            name: name("proj"),
            scope: root(200),
            profile: root(201),
            genesis_root: root(2),
        })
        .unwrap_err();
    let HistoryError::NameTaken(state) = refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.holder.kind, HolderKind::Project);
    assert_eq!(state.holder.name, "proj");
    assert_eq!(state.holder.state, HolderState::Live);
    assert_eq!(state.source, NameSource::Store);
}

#[test]
fn concurrent_removes_have_one_winner() {
    let temp = Temp::new("branch-removal-race");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (branch, _) = project(&history, "proj");
    drop(history);

    let left = writable(&path);
    let right = writable(&path);
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(move || left.mark_branch_removed(branch, 2_000));
        let right = scope.spawn(move || right.mark_branch_removed(branch, 2_001));
        (left.join().unwrap(), right.join().unwrap())
    });
    let wins = [&left, &right]
        .iter()
        .filter(|result| result.is_ok())
        .count();
    assert_eq!(wins, 1, "{left:?} / {right:?}");
    for error in [left.err(), right.err()].into_iter().flatten() {
        assert!(
            matches!(
                error,
                HistoryError::Missing(Missing::Branch) | HistoryError::Busy
            ),
            "{error:?}"
        );
    }
}

/// A live Branch's retained Commit still starts a fork through the
/// marker-filtered re-read: only the removal marker hides a source.
#[test]
fn a_live_commit_source_still_forks() {
    let temp = Temp::new("branch-removal-fork-live");
    let history = catalog(&temp);
    let (branch, _genesis) = project(&history, "proj");
    let live = history.branch(branch).unwrap().unwrap();
    let base = history.layer(live.base_layer).unwrap().unwrap().root;
    let outcome = history
        .commit_branch(&CommitRequest {
            branch,
            expected_head: live.head_commit,
            expected_base: live.base_layer,
            expected_root: base,
            candidate_root: root(9),
            profile: root(201),
            scope: root(200),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        })
        .unwrap();
    let CommitOutcome::Committed { record, .. } = outcome else {
        panic!("{outcome:?}");
    };
    let forked = history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(2),
            name: name("from-commit"),
            source: ForkSource::Commit {
                branch,
                commit: record.id,
            },
        })
        .unwrap();
    assert_eq!(forked.branch.name.as_str(), "from-commit");
    assert_eq!(forked.branch.head_commit, Some(record.id));
}

/// Forking from a Commit through a live Branch checks full DAG ancestry against
/// the live Branch head (or its base Layer when it has no Commit yet): commits
/// inherited after the creating Branch is removed, commits that entered via
/// merge (`second_parent`), and commits absorbed into the live Branch's base
/// Layer all succeed, while unrelated commits stay refused `NotInHistory`.
#[test]
fn fork_from_commit_follows_live_branch_ancestry_across_merges_and_published_layers() {
    use layerfs_history::records::{
        AddLayerOutcome, AddLayerRequest, BranchMergeRequest, MergeCommit, MergeHead, MergeSide,
    };
    use layerfs_history::NodeId;

    let temp = Temp::new("branch-fork-ancestry");
    let history = catalog(&temp);
    let (work, genesis) = project(&history, "proj");
    let commit_on = |branch: BranchId, root_byte: u8| {
        let live = history.branch(branch).unwrap().unwrap();
        let expected_root = match live.head_commit {
            Some(head) => history.commit(head).unwrap().unwrap().root,
            None => history.layer(live.base_layer).unwrap().unwrap().root,
        };
        let outcome = history
            .commit_branch(&CommitRequest {
                branch,
                expected_head: live.head_commit,
                expected_base: live.base_layer,
                expected_root,
                candidate_root: root(root_byte),
                profile: root(201),
                scope: root(200),
                second_parent: None,
                meta: CommitMeta::new(CommitVia::Files),
                force: false,
                required_head: None,
            })
            .unwrap();
        let CommitOutcome::Committed { record, .. } = outcome else {
            panic!("{outcome:?}");
        };
        record.id
    };

    // 1. Inherited Commit whose creating Branch (`work`) is removed while live
    //    Branch `b` moved ahead of it.
    let c1 = commit_on(work, 9);
    let b = branch_id(2);
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: b,
            name: name("b"),
            source: ForkSource::Commit {
                branch: work,
                commit: c1,
            },
        })
        .unwrap();
    let c2 = commit_on(b, 10);
    history.mark_branch_removed(work, 1_000).unwrap();

    let from_inherited = history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(3),
            name: name("from-inherited"),
            source: ForkSource::Commit {
                branch: b,
                commit: c1,
            },
        })
        .unwrap();
    assert_eq!(from_inherited.branch.head_commit, Some(c1));
    assert_eq!(from_inherited.branch.base_layer, genesis);
    assert_eq!(from_inherited.branch.forked_from, Some(NodeId::Commit(c1)));

    // 2. Commit that entered `b` via merge (`second_parent`), whose creating
    //    Branch (`side`) is then removed.
    let side = branch_id(4);
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: side,
            name: name("side"),
            source: ForkSource::Layer(genesis),
        })
        .unwrap();
    let c_side = commit_on(side, 11);
    history
        .merge_into_branch(&BranchMergeRequest {
            stack: stack(1),
            branch: b,
            name: name("b"),
            sides: [
                (MergeSide::Branch(b), NodeId::Commit(c2)),
                (MergeSide::Branch(side), NodeId::Commit(c_side)),
            ],
            head: MergeHead::Commit(Box::new(MergeCommit {
                base: genesis,
                parent: Some(c2),
                second_parent: NodeId::Commit(c_side),
                root: root(12),
                meta: CommitMeta::new(CommitVia::Merge),
                time_ms: None,
            })),
        })
        .unwrap();
    history.mark_branch_removed(side, 1_001).unwrap();

    let from_merged = history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(5),
            name: name("from-merged"),
            source: ForkSource::Commit {
                branch: b,
                commit: c_side,
            },
        })
        .unwrap();
    assert_eq!(from_merged.branch.head_commit, Some(c_side));
    assert_eq!(from_merged.branch.base_layer, genesis);
    assert_eq!(from_merged.branch.forked_from, Some(NodeId::Commit(c_side)));

    // 3. Commit published into a main Layer; `pub_child` forks from that Layer
    //    (`head_commit == None`) and forks at the absorbed Commit.
    let pub_src = branch_id(6);
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: pub_src,
            name: name("pub-src"),
            source: ForkSource::Layer(genesis),
        })
        .unwrap();
    let c_pub = commit_on(pub_src, 13);
    let AddLayerOutcome::Added { layer: layer1 } = history
        .add_layer(&AddLayerRequest {
            stack: stack(1),
            branch: pub_src,
            commit: c_pub,
            expected_stack_head: genesis,
            expected_branch_base: genesis,
        })
        .unwrap()
    else {
        panic!("expected Added");
    };
    history.mark_branch_removed(pub_src, 1_002).unwrap();

    let pub_child = branch_id(7);
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: pub_child,
            name: name("pub-child"),
            source: ForkSource::Layer(layer1.id),
        })
        .unwrap();
    assert_eq!(
        history.branch(pub_child).unwrap().unwrap().head_commit,
        None
    );

    let from_published = history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(8),
            name: name("from-published"),
            source: ForkSource::Commit {
                branch: pub_child,
                commit: c_pub,
            },
        })
        .unwrap();
    assert_eq!(from_published.branch.head_commit, Some(c_pub));
    assert_eq!(from_published.branch.base_layer, genesis);
    assert_eq!(
        from_published.branch.forked_from,
        Some(NodeId::Commit(c_pub))
    );
    // Committing on the forked Branch succeeds against its base_layer.
    let _ = commit_on(branch_id(8), 15);

    // Guard: an unrelated Commit is still refused `NotInHistory` whether the
    // source Branch sits on a Commit or on a published Layer.
    let unrelated = branch_id(9);
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: unrelated,
            name: name("unrelated"),
            source: ForkSource::Layer(genesis),
        })
        .unwrap();
    let c_other = commit_on(unrelated, 14);
    for (idx, source_branch) in [(10u8, b), (11u8, pub_child)] {
        assert!(matches!(
            history.fork(&ForkRequest {
                stack: stack(1),
                branch: branch_id(idx),
                name: name(&format!("bad-{idx}")),
                source: ForkSource::Commit {
                    branch: source_branch,
                    commit: c_other,
                },
            }),
            Err(HistoryError::NotInHistory("Commit"))
        ));
    }
}

/// Guard: even when the forked Commit is the source Branch's own head, missing
/// `commit_lineage` metadata is still refused `Missing(Commit)` instead of
/// silently creating a Branch on a damaged Commit.
#[test]
fn fork_from_head_commit_refuses_missing_lineage_row() {
    let temp = Temp::new("branch-fork-missing-lineage");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (work, _genesis) = project(&history, "proj");
    let live = history.branch(work).unwrap().unwrap();
    let base = history.layer(live.base_layer).unwrap().unwrap().root;
    let CommitOutcome::Committed { record: first, .. } = history
        .commit_branch(&CommitRequest {
            branch: work,
            expected_head: live.head_commit,
            expected_base: live.base_layer,
            expected_root: base,
            candidate_root: root(9),
            profile: root(201),
            scope: root(200),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        })
        .unwrap()
    else {
        panic!("expected first Committed");
    };
    let CommitOutcome::Committed { record, .. } = history
        .commit_branch(&CommitRequest {
            branch: work,
            expected_head: Some(first.id),
            expected_base: live.base_layer,
            expected_root: first.root,
            candidate_root: root(10),
            profile: root(201),
            scope: root(200),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        })
        .unwrap()
    else {
        panic!("expected second Committed");
    };
    drop(history);

    // Keep one lineage row so reopen does not treat the Store as pre-lineage
    // and backfill the deleted row.
    let connection = rusqlite::Connection::open(&path).unwrap();
    let deleted = connection
        .execute(
            "DELETE FROM commit_lineage WHERE commit_id = ?1",
            [record.id.as_slice()],
        )
        .unwrap();
    assert_eq!(deleted, 1);
    drop(connection);

    let history = writable(&path);
    assert!(matches!(
        history.fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(2),
            name: name("damaged-head"),
            source: ForkSource::Commit {
                branch: work,
                commit: record.id,
            },
        }),
        Err(HistoryError::Missing(Missing::Commit))
    ));
    assert!(history.branch(branch_id(2)).unwrap().is_none());
}

/// Randomized DAG oracle over commits, forks, merges, publishes and branch
/// removals: `fork` with `ForkSource::Commit` succeeds iff the source Branch is
/// live and the selected Commit is reachable in its full DAG history.
#[test]
fn fork_from_commit_matches_dag_oracle_across_random_histories() {
    use layerfs_history::records::{
        AddLayerOutcome, AddLayerRequest, BranchMergeRequest, MergeCommit, MergeHead, MergeSide,
    };
    use layerfs_history::{CommitId, NodeId};
    use std::collections::{HashMap, HashSet, VecDeque};

    let mut rng: u64 = 0x1711_f04c_a9ce_5701;
    let mut next = || {
        rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };

    let temp = Temp::new("branch-fork-dag-oracle");
    let history = catalog(&temp);
    let (work, genesis) = project(&history, "proj");

    let mut edges: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
    edges.insert(NodeId::Layer(genesis), Vec::new());
    let mut main_head = genesis;
    let mut live_branches: Vec<BranchId> = vec![work];
    let mut removed_branches: Vec<BranchId> = Vec::new();
    let mut commits: Vec<CommitId> = Vec::new();
    let mut next_branch_num: u64 = 2;
    let mut next_root_num: u64 = 10;

    let make_branch_id = |n: u64| {
        let mut body = [0u8; 16];
        body[..8].copy_from_slice(&n.to_be_bytes());
        BranchId::from_authority(body)
    };
    let make_root = |n: u64| {
        layerfs_content::ObjectId::for_bytes(
            &[b"fork-dag-oracle/".as_slice(), &n.to_be_bytes()].concat(),
        )
    };
    let reachable = |edges: &HashMap<NodeId, Vec<NodeId>>, ancestor: NodeId, start: NodeId| {
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([start]);
        while let Some(node) = queue.pop_front() {
            if node == ancestor {
                return true;
            }
            if seen.insert(node) {
                if let Some(parents) = edges.get(&node) {
                    queue.extend(parents.iter().copied());
                }
            }
        }
        false
    };

    for step in 0..80usize {
        match next() % 100 {
            0..=39 => {
                let branch = live_branches[(next() as usize) % live_branches.len()];
                let rec = history.branch(branch).unwrap().unwrap();
                let expected_root = match rec.head_commit {
                    Some(head) => history.commit(head).unwrap().unwrap().root,
                    None => history.layer(rec.base_layer).unwrap().unwrap().root,
                };
                next_root_num += 1;
                let CommitOutcome::Committed { record, .. } = history
                    .commit_branch(&CommitRequest {
                        branch,
                        expected_head: rec.head_commit,
                        expected_base: rec.base_layer,
                        expected_root,
                        candidate_root: make_root(next_root_num),
                        profile: root(201),
                        scope: root(200),
                        second_parent: None,
                        meta: CommitMeta::new(CommitVia::Files),
                        force: false,
                        required_head: None,
                    })
                    .unwrap()
                else {
                    panic!("expected Committed at step {step}");
                };
                let parent = record
                    .parent
                    .map_or(NodeId::Layer(record.base_layer), NodeId::Commit);
                edges.insert(NodeId::Commit(record.id), vec![parent]);
                commits.push(record.id);
            }
            40..=59 if live_branches.len() >= 2 => {
                let left = live_branches[(next() as usize) % live_branches.len()];
                let right = live_branches[(next() as usize) % live_branches.len()];
                if left == right {
                    continue;
                }
                let lb = history.branch(left).unwrap().unwrap();
                let rb = history.branch(right).unwrap().unwrap();
                let ln = lb
                    .head_commit
                    .map_or(NodeId::Layer(lb.base_layer), NodeId::Commit);
                let rn = rb
                    .head_commit
                    .map_or(NodeId::Layer(rb.base_layer), NodeId::Commit);
                if ln == rn {
                    continue;
                }
                next_root_num += 1;
                let snap = history
                    .merge_into_branch(&BranchMergeRequest {
                        stack: stack(1),
                        branch: left,
                        name: lb.name.clone(),
                        sides: [
                            (MergeSide::Branch(left), ln),
                            (MergeSide::Branch(right), rn),
                        ],
                        head: MergeHead::Commit(Box::new(MergeCommit {
                            base: lb.base_layer,
                            parent: lb.head_commit,
                            second_parent: rn,
                            root: make_root(next_root_num),
                            meta: CommitMeta::new(CommitVia::Merge),
                            time_ms: None,
                        })),
                    })
                    .unwrap();
                let cid = snap.branch.head_commit.unwrap();
                edges.insert(NodeId::Commit(cid), vec![ln, rn]);
                commits.push(cid);
            }
            60..=74 => {
                let branch = live_branches[(next() as usize) % live_branches.len()];
                let rec = history.branch(branch).unwrap().unwrap();
                let Some(commit) = rec.head_commit else {
                    continue;
                };
                if let Ok(AddLayerOutcome::Added { layer }) = history.add_layer(&AddLayerRequest {
                    stack: stack(1),
                    branch,
                    commit,
                    expected_stack_head: main_head,
                    expected_branch_base: rec.base_layer,
                }) {
                    edges.insert(
                        NodeId::Layer(layer.id),
                        vec![NodeId::Layer(main_head), NodeId::Commit(commit)],
                    );
                    main_head = layer.id;
                }
            }
            75..=89 => {
                next_branch_num += 1;
                let id = make_branch_id(next_branch_num);
                history
                    .fork(&ForkRequest {
                        stack: stack(1),
                        branch: id,
                        name: name(&format!("l-{next_branch_num}")),
                        source: ForkSource::Layer(main_head),
                    })
                    .unwrap();
                live_branches.push(id);
            }
            _ if live_branches.len() > 2 => {
                let idx = (next() as usize) % live_branches.len();
                let retired = live_branches.swap_remove(idx);
                history
                    .mark_branch_removed(retired, 2_000 + step as i64)
                    .unwrap();
                removed_branches.push(retired);
            }
            _ => {}
        }

        if !commits.is_empty() {
            let use_removed = !removed_branches.is_empty() && next() % 5 == 0;
            let source_branch = if use_removed {
                removed_branches[(next() as usize) % removed_branches.len()]
            } else {
                live_branches[(next() as usize) % live_branches.len()]
            };
            let target_commit = commits[(next() as usize) % commits.len()];
            next_branch_num += 1;
            let probe_id = make_branch_id(next_branch_num);
            let result = history.fork(&ForkRequest {
                stack: stack(1),
                branch: probe_id,
                name: name(&format!("p-{next_branch_num}")),
                source: ForkSource::Commit {
                    branch: source_branch,
                    commit: target_commit,
                },
            });
            if use_removed {
                assert!(
                    matches!(result, Err(HistoryError::Missing(Missing::Branch))),
                    "step {step}: expected Missing(Branch), got {result:?}"
                );
            } else {
                let sb = history.branch(source_branch).unwrap().unwrap();
                let start = sb
                    .head_commit
                    .map_or(NodeId::Layer(sb.base_layer), NodeId::Commit);
                let expected = reachable(&edges, NodeId::Commit(target_commit), start);
                match (expected, result) {
                    (true, Ok(snap)) => {
                        assert_eq!(snap.branch.head_commit, Some(target_commit));
                        live_branches.push(probe_id);
                    }
                    (false, Err(HistoryError::NotInHistory("Commit"))) => {}
                    (want, got) => panic!("step {step}: oracle={want}, got={got:?}"),
                }
            }
        }
    }
}
