//! Long histories through the catalog: the row a Workspace Commit publishes,
//! without the Workspace (#353, layerfs-project#407).
use crate::support::Fixture;
use layerfs_content::ObjectId;
use layerfs_history::{
    records::{CommitMeta, CommitOutcome, CommitRequest, CommitVia},
    BranchId, CommitId, HistoryName, LayerStackId, NodeId,
};

/// The fixture's project stack, read by the name `installed.rs` gives it.
fn stack(fixture: &Fixture) -> LayerStackId {
    fixture
        .service
        .store
        .history()
        .layer_stack_named(&HistoryName::new("installed").unwrap())
        .unwrap()
        .expect("the fixture's project")
        .id
}

fn id(fixture: &Fixture, name: &str) -> BranchId {
    BranchId::named(stack(fixture), &HistoryName::new(name).unwrap())
}

/// The newest node of Branch `name`: its head Commit, else its base Layer.
pub fn head(fixture: &Fixture, name: &str) -> NodeId {
    let branch = fixture
        .service
        .store
        .history()
        .branch(id(fixture, name))
        .unwrap()
        .unwrap();
    branch
        .head_commit
        .map_or(NodeId::Layer(branch.base_layer), NodeId::Commit)
}

pub fn root_of(fixture: &Fixture, node: NodeId) -> ObjectId {
    let history = fixture.service.store.history();
    match node {
        NodeId::Commit(commit) => history.commit(commit).unwrap().unwrap().root,
        NodeId::Layer(layer) => history.layer(layer).unwrap().unwrap().root,
    }
}

/// One Commit of `root` on the Branch's head. A root equal to the head's
/// makes none, so callers alternate roots.
pub fn commit(fixture: &Fixture, name: &str, root: ObjectId) -> CommitId {
    let history = fixture.service.store.history();
    let branch = history.branch(id(fixture, name)).unwrap().unwrap();
    let layers = history.layer_stack(stack(fixture)).unwrap().unwrap();
    let outcome = history
        .commit_branch(&CommitRequest {
            branch: branch.id,
            expected_head: branch.head_commit,
            expected_base: branch.base_layer,
            expected_root: root_of(fixture, head(fixture, name)),
            candidate_root: root,
            profile: layers.profile,
            scope: layers.scope,
            second_parent: None,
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
