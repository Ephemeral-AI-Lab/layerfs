//! What the record of a call says of bases that were counted too short (#1477):
//! how many, over files, chunks and leaves, and nothing where there is none.
use layerfs_store_service::{store::SaveCounters, telemetry::delta};

#[test]
fn a_call_names_the_bases_it_counted_short_and_only_those() {
    let mut before = SaveCounters::default();
    (before.delta.counted_short, before.pool.counted_short) = (4, 1);
    let mut after = before;
    after.delta.trials += 1;
    let said = delta(before, after).unwrap();
    assert_eq!(said.get("payload").unwrap().get_int("trials"), Some(1));
    assert!(said.get("counted_short").is_none());
    for (payload, leaves) in [(2, 0), (0, 3), (2, 3)] {
        let mut after = before;
        after.delta.counted_short += payload;
        after.pool.counted_short += leaves;
        let said = delta(before, after).unwrap();
        let both = (payload + leaves) as i64;
        assert_eq!(said.get_int("counted_short"), Some(both));
    }
}
