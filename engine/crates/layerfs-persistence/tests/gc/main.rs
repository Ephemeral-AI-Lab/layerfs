mod admission;
mod backfill;
mod fence;
mod intent_done;
mod metrics;
mod place_view;
mod place_writers;
mod protocol_trace;
mod semantic_admission;
#[path = "../support/mod.rs"]
mod support;
mod visibility_guard;

fn legacy(path: &std::path::Path, op: &[u8; 16], state: &str, evidence: &str) {
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE gc_intent SET state=?1, uncertain=(?1='uncertain'),
      owner_boot=CASE WHEN ?1='done' THEN NULL ELSE owner_boot END,
      owner_runtime=CASE WHEN ?1='done' THEN NULL ELSE owner_runtime END,
      evidence=CASE WHEN ?1='done' THEN ?2 ELSE evidence END WHERE op_id=?3",
            rusqlite::params![state, evidence, op.as_slice()]
        )
        .unwrap(),
        1
    );
}
