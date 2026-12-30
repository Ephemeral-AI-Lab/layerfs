//! §8 step 10 unit checks for the PostgreSQL rebuild, moved out of
//! `backend/postgresql/compact/`: product source holds no tests (the
//! product-boundary guard).
use layerfs_persistence::internals::{
    decode_kept_waste, effective_rank, encode_kept_waste, rebuild_pays, receipt, standby_satisfied,
    sync_name, sync_rank, ReceiptFacts, Replica,
};
use layerfs_persistence::{CompactKeptWaste, CompactPath, CompactResidue};

fn replica(name: &str, sync_state: &str) -> Replica {
    Replica {
        name: name.to_owned(),
        streaming: true,
        sync_state: sync_state.to_owned(),
    }
}

#[test]
fn the_standby_predicate_waits_only_for_a_named_standby() {
    // Below remote_write, or with no names, no standby is required.
    assert!(standby_satisfied(0, "", &[]));
    assert!(standby_satisfied(1, "", &[]));
    assert!(standby_satisfied(2, "", &[]));
    assert!(standby_satisfied(4, "  ", &[]));
    // At or above remote_write with names, a streaming sync/quorum standby
    // must exist.
    assert!(!standby_satisfied(2, "FIRST 1 (s1)", &[]));
    assert!(!standby_satisfied(4, "ANY 1 (s1)", &[]));
    assert!(standby_satisfied(
        2,
        "FIRST 1 (s1)",
        &[replica("s1", "sync")]
    ));
    assert!(!standby_satisfied(
        3,
        "ANY 2 (s1,s2)",
        &[replica("s1", "quorum")]
    ));
    assert!(standby_satisfied(
        3,
        "ANY 2 (s1,s2)",
        &[replica("s1", "quorum"), replica("s2", "quorum")]
    ));
}

#[test]
fn standby_names_follow_postgresql_matching_and_count_each_connection_once() {
    assert!(standby_satisfied(
        2,
        "FIRST 1 (ReplicaA)",
        &[replica("replicaa", "sync")]
    ));
    assert!(standby_satisfied(
        3,
        r#"ANY 2 ("Replica,A", "Replica""B")"#,
        &[
            replica("replica,a", "quorum"),
            replica("replica\"b", "quorum")
        ]
    ));
    assert!(!standby_satisfied(
        3,
        r#"ANY 2 (ReplicaA, "REPLICAA")"#,
        &[replica("replicaa", "quorum")]
    ));
    assert!(standby_satisfied(
        3,
        "ANY 2 (ReplicaA, *)",
        &[replica("replicaa", "quorum"), replica("other", "quorum")]
    ));
    assert!(!standby_satisfied(
        3,
        "ANY 2 (ReplicaA, *)",
        &[replica("replicaa", "quorum"), replica("other", "async")]
    ));
}

/// F50R5-1 (§8 step 10): PostgreSQL's legacy bare `synchronous_standby_names`
/// list is `FIRST 1 (names)`, not one synchronous standby per listed name. One
/// streaming sync standby satisfies `s1, s2`; the second name is priority, not
/// a second required standby.
#[test]
fn a_legacy_bare_standby_list_is_first_one() {
    assert!(standby_satisfied(2, "s1, s2", &[replica("s1", "sync")]));
    assert!(standby_satisfied(2, "s1, s2", &[replica("s2", "sync")]));
    assert!(!standby_satisfied(2, "s1, s2", &[]));
    assert!(standby_satisfied(2, "s1", &[replica("s1", "sync")]));
    assert!(!standby_satisfied(2, "s1", &[]));
}

/// F50R6-2 (§8 step 10): PostgreSQL's token spacing allows no whitespace
/// between `num_sync` and the list's `(` (`FIRST 2(s1,s2)`, `ANY 1(s1)`), and
/// a standby name that starts with `first` or `any` is a legacy name, not the
/// keyword followed by a remainder.
#[test]
fn standby_forms_parse_without_spacing_and_names_keep_their_prefix() {
    // No space between the count and the list.
    assert!(standby_satisfied(
        2,
        "FIRST 2(s1,s2)",
        &[replica("s1", "sync"), replica("s2", "sync")]
    ));
    assert!(!standby_satisfied(
        2,
        "FIRST 2(s1,s2)",
        &[replica("s1", "sync")]
    ));
    assert!(standby_satisfied(
        2,
        "ANY 1(s1)",
        &[replica("s1", "quorum")]
    ));
    assert!(!standby_satisfied(2, "ANY 1(s1)", &[]));
    // `first_standby`/`anybody` are names; the old prefix match read the
    // remainder as the name instead.
    assert!(standby_satisfied(
        2,
        "first_standby",
        &[replica("first_standby", "sync")]
    ));
    assert!(!standby_satisfied(
        2,
        "first_standby",
        &[replica("first", "sync")]
    ));
    assert!(standby_satisfied(
        2,
        "anybody",
        &[replica("anybody", "sync")]
    ));
    assert!(!standby_satisfied(2, "anybody", &[replica("any", "sync")]));
}

#[test]
fn synchronous_commit_strength_is_the_spec_order() {
    assert_eq!(sync_rank("off"), 0);
    assert_eq!(sync_rank("local"), 1);
    assert_eq!(sync_rank("remote_write"), 2);
    assert_eq!(sync_rank("on"), 3);
    assert_eq!(sync_rank("remote_apply"), 4);
    assert_eq!(sync_name(4), "remote_apply");
    assert_eq!(sync_name(0), "off");
}

#[test]
fn the_effective_sync_floor_is_local() {
    // The effective level is the stronger of the two; there is no floor, so
    // two `off` settings stay `off` (§8 step 10).
    assert_eq!(effective_rank("off", "off"), 0);
    assert_eq!(effective_rank("local", "off"), 1);
    assert_eq!(effective_rank("off", "remote_apply"), 4);
    assert_eq!(effective_rank("on", "off"), 3);
}

/// The `gc_op.kept_waste` bytea round-trips the whole §11 part, references
/// and capped flag included; a corrupt blob is refused, never zeroed.
#[test]
fn kept_waste_round_trips_through_the_op_blob() {
    let waste = CompactKeptWaste {
        dead_in_retained_packs_bytes: 5,
        delta_bases_bytes: 7,
        delta_base_references: vec![[9; 32], [10; 32]],
        delta_base_references_capped: true,
        inode_blocks_bytes: 11,
    };
    let bytes = encode_kept_waste(&waste);
    assert_eq!(decode_kept_waste(&bytes).unwrap(), waste);
    let mut broken = bytes;
    broken[0] = 2;
    assert!(decode_kept_waste(&broken).is_err());
}

/// A resumed `G + 1` run with dead bytes and no relation delta reports
/// `no-shrink` rather than the misleading `no-waste`.
#[test]
fn a_resumed_rebuild_with_no_relation_delta_explains_no_shrink() {
    let receipt = receipt(ReceiptFacts {
        path: CompactPath::Rebuild,
        generation_before: 1,
        generation_after: 2,
        dead_bytes: 60,
        logical_discarded: 46,
        sqlite_reusable: None,
        physical_shrink: 0,
        kept_waste: CompactKeptWaste::default(),
        peak_temp_bytes: 57_344,
        residue: CompactResidue::default(),
        total_stored: 1_000,
        history_rows: 1,
    });
    assert!(receipt
        .zero_reasons
        .iter()
        .any(|zero| zero.field == "physicalShrink" && zero.reason == "no-shrink"));
    assert!(receipt
        .zero_reasons
        .iter()
        .any(|zero| zero.field == "backendReusable" && zero.reason == "postgresql-in-place"));
}

#[test]
fn an_empty_mark_explains_every_zero_in_order_on_both_backends() {
    for (sqlite_reusable, reason) in [(None, "postgresql-in-place"), (Some(0), "none-path")] {
        let result = receipt(ReceiptFacts {
            path: CompactPath::None,
            generation_before: 1,
            generation_after: 1,
            dead_bytes: 0,
            logical_discarded: 0,
            sqlite_reusable,
            physical_shrink: 0,
            kept_waste: CompactKeptWaste::default(),
            peak_temp_bytes: 0,
            residue: CompactResidue::default(),
            total_stored: 0,
            history_rows: 0,
        });
        assert_eq!(result.backend_reusable, 0);
        assert!(result.estimate);
        assert_eq!(
            result
                .zero_reasons
                .iter()
                .map(|zero| (zero.field, zero.reason))
                .collect::<Vec<_>>(),
            [
                ("deadBytesBound", "empty-store"),
                ("deadBytesRefined", "empty-store"),
                ("logicalDiscarded", "no-history"),
                ("physicalShrink", "none-path"),
                ("backendReusable", reason),
                ("keptWaste", "no-waste"),
                ("peakTempBytes", "none-path"),
            ]
        );
    }
}

/// §3 decides over the mark's snapshot totals. A publication after the mark
/// lifts a live Store total; the same retained set then reads as mostly dead
/// against that later total, so the round must keep the mark's denominator.
#[test]
fn the_rebuild_decision_uses_the_mark_snapshot_total() {
    // The mark measured 1000 stored with 950 retained: 5% dead, below the
    // threshold, so the round takes `none`.
    assert!(!rebuild_pays(1_000, 1_000 - 950));
    // The same retained set against a live total moved to 2000 by a post-mark
    // publication would read as >50% dead and rebuild the Store.
    assert!(rebuild_pays(2_000, 2_000 - 950));
    // The round passes the mark's 1000, so the decision stays `none`.
    assert!(!rebuild_pays(1_000, 1_000 - 950));
}

#[test]
fn the_shared_threshold_requires_a_nonempty_store_and_at_least_a_tenth() {
    assert!(!rebuild_pays(0, 0));
    assert!(!rebuild_pays(0, 1));
    assert!(!rebuild_pays(1_001, 100));
    assert!(rebuild_pays(1_000, 100));
    assert!(rebuild_pays(u64::MAX, u64::MAX));
}
