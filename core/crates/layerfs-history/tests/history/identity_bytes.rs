//! Fixed Commit, Layer and Branch identities.
//!
//! Commit and Layer identities are stored in every history row and derived again
//! whenever a record is checked, so a changed derivation would make existing
//! history unreadable. A Branch's identity is derived only when the Branch is
//! made: a changed derivation would give the same name another ID.
//!
//! The expected values were computed outside this crate, with a separate BLAKE3
//! and the layouts `identity.rs` documents. A failure here is an identity break
//! and needs the owner's approval: never update a value to match.

use layerfs_content::merge::{LwwDecision, MergeUnit};
use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, CommitAttempt, CommitId, CommitMeta, CommitStatistics, CommitVia, HistoryName,
    LayerId, LayerStackId, NodeId,
};

const FIRST_LAYER: &str = "3281cc7363ed11654e2746767b000963db194d1dac85105888bd08e66a08924b2c";
const SECOND_LAYER: &str = "326af17bd98d3c239a15cdcfb00f53a141fb6249439f30568e3f68ec7a8bdd87f6";
const FIRST_COMMIT: &str = "12bc5ef3479c6265e77c82f8c2735191cf794c0fe206bba469b676ba84273d25d8";
const CHILD_COMMIT: &str = "1288587a3f919f1772e5335b27e8ec5528912de7eaad4541ab661496f51ad9e622";

fn root(byte: u8) -> ObjectId {
    ObjectId::from_bytes(&[byte; 32]).unwrap()
}

fn first_layer() -> LayerId {
    LayerId::derive(LayerStackId::from_authority([0x51; 16]), None, root(0xa1))
}

fn second_layer() -> LayerId {
    let stack = LayerStackId::from_authority([0x51; 16]);
    LayerId::derive(stack, Some(first_layer()), root(0xb2))
}

fn plain() -> CommitMeta {
    CommitMeta::new(CommitVia::Workspace)
}

fn first_commit() -> CommitId {
    CommitId::derive(root(0xa1), None, first_layer(), None, &plain())
}

/// The child of [`first_commit`] over the first Layer.
fn child(second_parent: Option<NodeId>, meta: &CommitMeta) -> String {
    let parent = Some(first_commit());
    CommitId::derive(root(0xb2), parent, first_layer(), second_parent, meta).to_string()
}

#[test]
fn a_layer_id_is_fixed_with_and_without_a_parent() {
    assert_eq!(first_layer().to_string(), FIRST_LAYER);
    assert_eq!(second_layer().to_string(), SECOND_LAYER);
}

/// The ID stored for a Branch that is made by name.
#[test]
fn a_named_branch_id_is_fixed() {
    let stack = LayerStackId::from_authority([0x51; 16]);
    let branch = BranchId::named(stack, &HistoryName::new("fix-login").unwrap());
    assert_eq!(branch.to_string(), "115a11442b1c7ebb4f1dbfd1093d15c034");
}

#[test]
fn a_commit_id_without_optional_fields_is_fixed() {
    assert_eq!(first_commit().to_string(), FIRST_COMMIT);
    assert_eq!(child(None, &plain()), CHILD_COMMIT);
}

#[test]
fn a_commit_id_is_fixed_for_each_optional_field_alone() {
    let commit = Some(NodeId::Commit(first_commit()));
    let layer = Some(NodeId::Layer(second_layer()));
    let branch = Some(BranchId::from_authority([0x52; 16]));
    let attempt = Some(CommitAttempt::from_bytes([7; 16]));
    let message = |text: &str| Some(text.to_owned());
    #[rustfmt::skip]
    let cases = [
        ("second parent, a Commit", commit, plain(),
         "12fd05a3dcf6db0f362e0f74aea2f4d63e1278a89b14d7a28edcce08fc2109fbbe"),
        ("second parent, a Layer", layer, plain(),
         "121c3bbb24a90faa69345013b3ba2ff87105ad36086227d155058fb01554c06718"),
        ("via files", None, CommitMeta::new(CommitVia::Files),
         "1219cef2ab0344b381e9a6672b0c0bf2f4e80d7f296db00edf97755686193e1358"),
        ("via merge", None, CommitMeta::new(CommitVia::Merge),
         "12536122f9b5ee1974b3951ebcfc502a9ea74f43fcffe35f5dc2bc882f03ba59ea"),
        ("branch", None, CommitMeta { branch, ..plain() },
         "12d6259dda0d7cdd30adcb865b82e71fa6783885b53aad9baf12e1c1a95ef3369b"),
        ("message", None, CommitMeta { message: message("fix login"), ..plain() },
         "12446cad9b068c62ee81ae98426c9af6431a0798bc8ae57dca1885cdd01602dc5e"),
        ("an empty message", None, CommitMeta { message: message(""), ..plain() },
         "1269d669bfde46a95973bcd50b545ef47cc15f55731a547a0a7ff2924bb21d7a53"),
        ("merged from a Commit", None, CommitMeta { merged_from: commit, ..plain() },
         "123201dc3186385fef35c54e7795a265d27f36d074fb1e00769b9fb231294778c8"),
        ("merged from a Layer", None, CommitMeta { merged_from: layer, ..plain() },
         "12a6ac468c1cbb9b857a3a980b9fd4a5128512d14e3c034fe2ec68875d27ba102c"),
        ("displaced head", None, CommitMeta { displaced: Some(first_commit()), ..plain() },
         "12f693afd8bdbd9ab22690d267db71495d274fd0b8dc9f249b2bee8b2ccaf7a8fb"),
        ("attempt", None, CommitMeta { attempt, ..plain() },
         "1266a13010d4a32b9092e737e692048f971eef63f254d5490afbf5eb8208960928"),
        ("caller", None, CommitMeta { caller: message("claude_code_1"), ..plain() },
         "12f9bf257b56dd6d37fc62ac0e4474cf6e6a625f4d24610a791ed480829e0294ac"),
    ];
    for (name, second_parent, meta, expected) in cases {
        assert_eq!(child(second_parent, &meta), expected, "{name}");
    }
}

/// Every optional field at once, in their hashed order. The facts outside the
/// identity (time, merge decisions, units, byte statistics) must not move it.
#[test]
fn a_commit_id_with_every_field_is_fixed() {
    let mut meta = CommitMeta::new(CommitVia::Merge);
    meta.branch = Some(BranchId::from_authority([0x52; 16]));
    meta.message = Some("fix login".to_owned());
    meta.merged_from = Some(NodeId::Layer(second_layer()));
    meta.displaced = Some(first_commit());
    meta.attempt = Some(CommitAttempt::from_bytes([7; 16]));
    meta.caller = Some("claude_code_1".to_owned());
    let expected = "1289dbc94df8ca359bfe9d4a74f64779f0148b8fca099b2fb78781af1eac5f6614";
    let second_parent = Some(NodeId::Layer(second_layer()));
    assert_eq!(child(second_parent, &meta), expected);
    meta.time_ms = 1_800_000_000_000;
    meta.lww = vec![LwwDecision {
        path: "/notes.md".to_owned(),
        kept_ours: true,
        deleted: false,
        rule: "*.md".to_owned(),
    }];
    meta.lww_truncated = true;
    meta.units = vec![MergeUnit {
        name: "docs".to_owned(),
        patterns: vec!["/docs/".to_owned()],
    }];
    meta.statistics = CommitStatistics {
        logical: 1,
        new_canonical: 2,
        new_stored: 3,
        new_metadata: 4,
    };
    assert_eq!(child(second_parent, &meta), expected);
}
