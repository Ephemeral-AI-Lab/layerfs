//! `lost(store, file)`: what the Store holds that another file of it does
//! not, which is what a restore of that file over it would drop. Each case
//! is asked both ways: an older file misses what the Store gained or
//! removed, and the newer one misses nothing of the older Store.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support;

use layerfs_history::records::{
    AddLayerOutcome, AddLayerRequest, BranchMergeRequest, CommitMeta, CommitOutcome, CommitRequest,
    CommitVia, ForkRequest, ForkSource, GcIntent, GcIntentKind, GcScopeKind, MergeHead, MergeSide,
    PathRemovalRequest, StackInitialization,
};
use layerfs_history::{BranchId, HistoryCatalog, HistoryCatalogConfig, LayerStackId, NodeId};
use layerfs_persistence::{
    lost, Losses, Lost, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::StoragePolicy;
use std::path::{Path, PathBuf};
use support::{branch_id, checked, name, root, stack, Temp};

const BINDING: &[u8] = b"lost-binding";
const CURSOR: [u8; 32] = [43; 32];
const WORK: u8 = 1;

fn config(path: &Path) -> PersistenceConfig {
    PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

/// A Store file that is opened only while something is written, so that each
/// comparison reads files no one holds, as a restore does.
struct Copy(PathBuf);

impl Copy {
    /// Project `shop` with Branch `work`, one Commit on it.
    fn first(temp: &Temp) -> Self {
        let path = temp.join("first");
        let handles = SqliteHandles::create(
            config(&path),
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: BINDING.to_vec(),
                cursor_key: CURSOR,
                incarnation: 3,
            },
        )
        .unwrap();
        drop(handles);
        let copy = Self(path);
        copy.write(|history| {
            project(history, stack(1), "shop");
            fork(history, WORK, "work");
            commit(history, branch_id(WORK), 5, false);
        });
        copy
    }

    /// Another file of this Store, as it is now. The Store is opened
    /// writable, because only such a close removes its sidecars.
    fn copy(&self, temp: &Temp, label: &str) -> Self {
        let path = temp.join(label);
        let handles = SqliteHandles::open_writable(config(&self.0), BINDING, CURSOR).unwrap();
        handles.snapshot_observed(&path, &mut |_, _| {}).unwrap();
        Self(path)
    }

    fn write(&self, work: impl FnOnce(&dyn HistoryCatalog)) {
        let handles = SqliteHandles::open_writable(config(&self.0), BINDING, CURSOR).unwrap();
        work(&handles.history);
    }

    /// What `file` would drop of this Store. Neither file is left open.
    fn loses(&self, file: &Self) -> Vec<Lost> {
        let losses = lost(&self.0, &file.0).unwrap();
        assert_eq!(losses.count, losses.first.len() as u64, "{losses:?}");
        #[cfg(target_os = "linux")]
        for path in [&self.0, &file.0] {
            for suffix in ["-wal", "-shm"] {
                let sidecar = format!("{}{suffix}", path.display());
                assert!(!std::path::Path::new(&sidecar).exists(), "{sidecar}");
            }
        }
        losses.first
    }
}

fn project(history: &dyn HistoryCatalog, id: LayerStackId, text: &str) {
    history
        .initialize_layerstack(&StackInitialization {
            logical: 10,
            stack: id,
            name: name(text),
            scope: root(200),
            profile: root(201),
            genesis_root: root(1),
        })
        .unwrap();
}

/// Branch `id` of `shop`, from the published line.
fn fork(history: &dyn HistoryCatalog, id: u8, text: &str) {
    let head = history.layer_stack(stack(1)).unwrap().unwrap().head_layer;
    fork_at(history, id, text, ForkSource::Layer(head));
}

fn fork_at(history: &dyn HistoryCatalog, id: u8, text: &str, source: ForkSource) {
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(id),
            name: name(text),
            source,
        })
        .unwrap();
}

/// One Commit of root `tag`; with `force`, one that expects the Branch's
/// base alone and so displaces its head.
fn commit(history: &dyn HistoryCatalog, branch: BranchId, tag: u8, force: bool) {
    let record = history.branch(branch).unwrap().unwrap();
    let expected_head = record.head_commit.filter(|_| !force);
    let current = match expected_head {
        Some(head) => history.commit(head).unwrap().unwrap().root,
        None => history.layer(record.base_layer).unwrap().unwrap().root,
    };
    let outcome = history
        .commit_branch(&CommitRequest {
            branch,
            expected_head,
            expected_base: record.base_layer,
            expected_root: current,
            candidate_root: root(tag),
            profile: root(201),
            scope: root(200),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force,
            required_head: None,
        })
        .unwrap();
    assert!(
        matches!(outcome, CommitOutcome::Committed { .. }),
        "{outcome:?}"
    );
}

fn head(history: &dyn HistoryCatalog, id: u8) -> NodeId {
    let record = history.branch(branch_id(id)).unwrap().unwrap();
    record
        .head_commit
        .map_or(NodeId::Layer(record.base_layer), NodeId::Commit)
}

/// Moves `work`, at `from`, forward to node `to` of the other side.
fn forward(from: NodeId, side: MergeSide, to: NodeId) -> BranchMergeRequest {
    BranchMergeRequest {
        stack: stack(1),
        branch: branch_id(WORK),
        name: name("work"),
        sides: [(MergeSide::Branch(branch_id(WORK)), from), (side, to)],
        head: MergeHead::Node(to),
    }
}

/// Publishes the Branch's head to `main`.
fn publish(history: &dyn HistoryCatalog, id: u8) {
    let record = history.branch(branch_id(id)).unwrap().unwrap();
    let outcome = history
        .add_layer(&AddLayerRequest {
            stack: stack(1),
            branch: branch_id(id),
            commit: record.head_commit.unwrap(),
            expected_stack_head: history.layer_stack(stack(1)).unwrap().unwrap().head_layer,
            expected_branch_base: record.base_layer,
        })
        .unwrap();
    assert!(
        matches!(outcome, AddLayerOutcome::Added { .. }),
        "{outcome:?}"
    );
}

fn hide(history: &dyn HistoryCatalog, path: &[u8], op: u8) {
    let id = stack(1);
    let intent = GcIntent::operation(
        [op; 16],
        GcIntentKind::Removal,
        GcScopeKind::Project,
        id.as_slice(),
    )
    .named(Some("shop"), None);
    let request = PathRemovalRequest {
        stack: id,
        path: path.to_vec(),
        removed_ms: 1_000,
    };
    history
        .gc_remove_path(&request, &checked(history, id), &intent)
        .unwrap();
}

fn shop() -> String {
    "shop".to_owned()
}

fn commits(branch: &str) -> Lost {
    Lost::Commits {
        project: shop(),
        branch: branch.to_owned(),
    }
}

/// After `change`, the Store loses `expected` to the file from before it,
/// and that file, were it the Store, nothing to the one from after it.
fn one_change(label: &str, change: impl FnOnce(&dyn HistoryCatalog), expected: &[Lost]) {
    let temp = Temp::new(label);
    let store = Copy::first(&temp);
    let older = store.copy(&temp, "older");
    assert_eq!(store.loses(&older), [], "{label}: the same history");
    store.write(change);
    assert_eq!(store.loses(&older), expected, "{label}: the older file");
    assert_eq!(older.loses(&store), [], "{label}: the newer file");
}

#[test]
fn an_older_file_misses_each_change_and_a_newer_one_misses_none() {
    one_change(
        "commit",
        |history| commit(history, branch_id(WORK), 6, false),
        &[commits("work")],
    );
    one_change(
        "fork",
        |history| fork(history, 2, "look"),
        &[Lost::Branch {
            project: shop(),
            branch: "look".to_owned(),
        }],
    );
    one_change(
        "branch-removed",
        |history| history.mark_branch_removed(branch_id(WORK), 1_000).unwrap(),
        &[Lost::BranchRemoval {
            project: shop(),
            branch: "work".to_owned(),
            collected: false,
        }],
    );
    one_change(
        "published",
        |history| publish(history, WORK),
        &[commits("main")],
    );
    one_change(
        "hidden",
        |history| hide(history, b"a.txt", 1),
        &[Lost::HiddenPaths {
            project: shop(),
            count: 1,
        }],
    );
    one_change(
        "project-made",
        |history| project(history, stack(2), "lab"),
        &[Lost::Project {
            project: "lab".to_owned(),
        }],
    );
    one_change(
        "project-removed",
        |history| history.mark_stack_deleted(stack(1), 1_000).unwrap(),
        &[Lost::ProjectRemoval {
            project: shop(),
            collected: false,
        }],
    );
}

/// A Branch made and removed again since the file leaves nothing to lose.
#[test]
fn a_branch_the_file_never_had_is_no_loss_once_removed() {
    one_change(
        "made-and-removed",
        |history| {
            fork(history, 2, "look");
            commit(history, branch_id(2), 6, false);
            history.mark_branch_removed(branch_id(2), 1_000).unwrap();
        },
        &[],
    );
}

/// Made and removed here meanwhile, a Branch takes serials and an epoch the
/// file's own new Branches and project take too. The Store never had those,
/// and with no compaction it would name them if it had.
#[test]
fn a_file_with_new_branches_covers_a_store_that_dropped_a_scratch_branch() {
    let temp = Temp::new("scratch");
    let store = Copy::first(&temp);
    let file = store.copy(&temp, "file");
    store.write(|history| {
        fork(history, 2, "tmp");
        commit(history, branch_id(2), 6, false);
        commit(history, branch_id(2), 7, false);
        history.mark_branch_removed(branch_id(2), 1_000).unwrap();
    });
    file.write(|history| {
        fork(history, 3, "bare");
        fork(history, 4, "feature");
        commit(history, branch_id(4), 8, false);
        project(history, stack(2), "lab");
    });
    assert_eq!(store.loses(&file), []);
}

/// The file's Branch holds the Store's head by its line, through a merge and
/// through `main`, wherever the head went since.
#[test]
fn a_head_the_files_branch_merged_or_published_is_held() {
    let temp = Temp::new("held");
    let store = Copy::first(&temp);
    let file = store.copy(&temp, "file");
    file.write(|history| {
        // `work` is published, moves to the published line, and goes on
        publish(history, WORK);
        let line = NodeId::Layer(history.layer_stack(stack(1)).unwrap().unwrap().head_layer);
        history
            .merge_into_branch(&forward(head(history, WORK), MergeSide::Main, line))
            .unwrap();
        assert_eq!(head(history, WORK), line, "at the Layer, with no Commit");
    });
    assert_eq!(store.loses(&file), []);
    // the older one has neither the Layer nor `work` at it
    assert_eq!(file.loses(&store), [commits("main"), commits("work")]);
    file.write(|history| {
        commit(history, branch_id(WORK), 7, false);
        commit(history, branch_id(WORK), 8, false);
    });
    assert_eq!(store.loses(&file), []);
}

/// The Store moved a Branch onto Commits the file has too, on another
/// Branch. The file has every Commit, and still loses where the Branch is.
#[test]
fn a_branch_moved_onto_commits_the_file_holds_elsewhere_is_lost() {
    let temp = Temp::new("moved");
    let store = Copy::first(&temp);
    store.write(|history| {
        let NodeId::Commit(at) = head(history, WORK) else {
            panic!("work has a Commit")
        };
        let source = ForkSource::Commit {
            branch: branch_id(WORK),
            commit: at,
        };
        fork_at(history, 2, "ahead", source);
        commit(history, branch_id(2), 6, false);
    });
    let file = store.copy(&temp, "file");
    store.write(|history| {
        let (work, ahead) = (head(history, WORK), head(history, 2));
        history
            .merge_into_branch(&forward(work, MergeSide::Branch(branch_id(2)), ahead))
            .unwrap();
        assert_eq!(head(history, WORK), ahead);
    });
    assert_eq!(store.loses(&file), [commits("work")]);
    assert_eq!(file.loses(&store), []);
}

/// Two files that each went on from the same one: neither may replace the
/// other, and each side's own Branch is named.
#[test]
fn files_that_went_different_ways_each_lose_something() {
    let temp = Temp::new("diverged");
    let store = Copy::first(&temp);
    let file = store.copy(&temp, "file");
    store.write(|history| commit(history, branch_id(WORK), 6, false));
    file.write(|history| {
        commit(history, branch_id(WORK), 7, false);
        fork(history, 3, "theirs");
    });
    store.write(|history| fork(history, 2, "ours"));
    let made = |branch: &str| Lost::Branch {
        project: shop(),
        branch: branch.to_owned(),
    };
    assert_eq!(store.loses(&file), [commits("work"), made("ours")]);
    assert_eq!(file.loses(&store), [commits("work"), made("theirs")]);
}

/// A forced Commit does not have the head it displaced in its history: a
/// file whose Branch was moved that way does not hold the Store's work.
#[test]
fn a_head_the_file_displaced_by_force_is_lost() {
    let temp = Temp::new("forced");
    let store = Copy::first(&temp);
    let file = store.copy(&temp, "file");
    file.write(|history| commit(history, branch_id(WORK), 7, true));
    assert_eq!(store.loses(&file), [commits("work")]);
}

/// More Branches than one page holds are all compared; the first few are
/// named and the rest counted.
#[test]
fn every_page_is_compared_and_a_few_losses_are_named() {
    const MADE: u16 = 600;
    let temp = Temp::new("pages");
    let store = Copy::first(&temp);
    let older = store.copy(&temp, "older");
    let id = |n: u16| {
        let mut body = [7; 16];
        body[..2].copy_from_slice(&n.to_be_bytes());
        BranchId::from_authority(body)
    };
    store.write(|history| {
        let source = history.layer_stack(stack(1)).unwrap().unwrap().head_layer;
        for n in 0..MADE {
            history
                .fork(&ForkRequest {
                    stack: stack(1),
                    branch: id(n),
                    name: name(&format!("b{n}")),
                    source: ForkSource::Layer(source),
                })
                .unwrap();
        }
    });
    let losses = lost(&store.0, &older.0).unwrap();
    assert_eq!(losses.count, u64::from(MADE));
    assert_eq!(losses.first.len(), Losses::NAMED);
    assert_eq!(older.loses(&store), []);

    // one Branch on the last page moved: it alone is lost to the copy
    let newer = store.copy(&temp, "newer");
    store.write(|history| commit(history, id(MADE - 1), 6, false));
    assert_eq!(store.loses(&newer), [commits(&format!("b{}", MADE - 1))]);
}
