mod backend_contract;
mod compact;
mod compact_fixtures;
#[path = "../support/compact_tables.rs"]
mod compact_tables;
mod compact_units;
mod dead_imports;
mod fence;
mod holder;
mod hybrid_and_plugin_pg;
mod mark;
mod mark_edges;
#[path = "../support/old_import.rs"]
mod old_import;
mod publication_contract;
mod sessions;
#[path = "../support/mod.rs"]
mod support;

fn legacy(db: &mut postgres::Client, op: &[u8; 16], state: &str, evidence: &str) {
    assert_eq!(
        db.execute(
            "UPDATE gc_intent SET state=CASE WHEN $1='flagged' THEN 'live' ELSE $1 END,
      uncertain=($1 IN ('uncertain','flagged')),
      owner_boot=CASE WHEN $1='done' THEN NULL ELSE owner_boot END,
      owner_runtime=CASE WHEN $1='done' THEN NULL ELSE owner_runtime END,
      evidence=CASE WHEN $1='done' THEN $2 ELSE evidence END WHERE op_id=$3",
            &[&state, &evidence, &op.as_slice()]
        )
        .unwrap(),
        1
    );
}

fn sqlite_legacy(path: &std::path::Path, op: &[u8; 16], state: &str, evidence: &str) {
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE gc_intent SET state=CASE WHEN ?1='flagged' THEN 'live' ELSE ?1 END,
      uncertain=(?1 IN ('uncertain','flagged')),
      owner_boot=CASE WHEN ?1='done' THEN NULL ELSE owner_boot END,
      owner_runtime=CASE WHEN ?1='done' THEN NULL ELSE owner_runtime END,
      evidence=CASE WHEN ?1='done' THEN ?2 ELSE evidence END WHERE op_id=?3",
            rusqlite::params![state, evidence, op.as_slice()]
        )
        .unwrap(),
        1
    );
}
