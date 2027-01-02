mod artifacts;
mod capacity;
mod compact;
#[path = "../support/compact_tables.rs"]
mod compact_tables;
mod crash;
mod dead_imports;
mod done;
mod fixtures;
mod matrix;
#[path = "../support/old_import.rs"]
mod old_import;
mod repack;
#[path = "../support/mod.rs"]
mod support;
mod units;
mod values;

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
