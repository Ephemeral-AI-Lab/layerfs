//! B1 auxiliary rows, and the rows an import of an older version left.
#[path = "../support/old_import.rs"]
mod old_import;

use crate::support;
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    diagnostic::{Observation, Options, Outcome},
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::StoragePolicy;
struct Fixture {
    temp: support::Temp,
    handles: SqliteHandles,
}
impl Fixture {
    fn new() -> Self {
        let temp = support::Temp::new("diagnostic-inventory");
        let handles = SqliteHandles::create(
            PersistenceConfig::sqlite(temp.join("store.sqlite"))
                .with_sqlite_profile(SqlitePersistenceProfile::Normal)
                .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables),
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: b"inventory-doctor".to_vec(),
                cursor_key: [9; 32],
                incarnation: 1,
            },
        )
        .unwrap();
        Self { temp, handles }
    }
    fn raw(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.temp.join("store.sqlite")).unwrap()
    }
    fn audit(&self, quick: bool) -> Vec<Observation> {
        let before = self.handles.diagnostics().unwrap();
        let mut out = Vec::new();
        self.handles
            .diagnose(
                Options {
                    quick,
                    ..Options::default()
                },
                &mut |o| out.push(o),
            )
            .unwrap();
        let after = self.handles.diagnostics().unwrap();
        assert_eq!(before.write_transactions, after.write_transactions);
        out
    }
}
fn clean(out: &[Observation]) {
    assert!(
        !out.iter()
            .any(|o| o.outcome == Outcome::Fail || o.outcome == Outcome::Unknown),
        "{out:?}"
    );
}
fn failed(out: &[Observation], id: &str) {
    assert!(
        out.iter().any(|o| o.id == id && o.outcome == Outcome::Fail),
        "missing{id}: {out:?}"
    );
}
#[test]
fn rows_an_older_import_left_are_counted_and_no_failure() {
    let f = Fixture::new();
    let noted = |quick, rows| {
        let out = f.audit(quick);
        clean(&out);
        let note = out.iter().find(|o| o.id == "store.acquisition.rows");
        let message = &note.expect("the count").message;
        assert!(
            message.starts_with(&format!("{rows} import rows")),
            "{message}"
        );
    };
    noted(true, 0);
    let raw = f.raw();
    raw.execute_batch(&old_import::rows(false, [3; 16], 4))
        .unwrap();
    noted(true, 10);
    noted(false, 10);
    // What no version writes is no failure either: nothing reads it.
    raw.execute_batch("UPDATE init_operation SET held_rows=1,phase=6; DELETE FROM init_host_file")
        .unwrap();
    noted(true, 6);
    // The numbers the operations took stay taken.
    raw.execute_batch("DELETE FROM init_entry; DELETE FROM init_operation")
        .unwrap();
    noted(true, 0);
}
#[test]
fn allocator_and_accounting_damage_are_not_hidden_by_empty_heads() {
    for(sql,id)in[
  ("UPDATE store_totals SET canonical=1","store.catalog.canonical_total"),
  ("UPDATE store_totals SET stored=1","store.catalog.stored_total"),
  ("UPDATE store_totals SET logical=1","store.catalog.logical_total"),
  ("INSERT INTO scope_allocator(scope_id,highwater,authority_id) VALUES(zeroblob(32),100,zeroblob(32))","store.catalog.scope"),
 ]{let f=Fixture::new();clean(&f.audit(true));f.raw().execute_batch(sql).unwrap();failed(&f.audit(true),id);}
}
#[test]
fn opaque_retained_merge_records_get_structural_owner_checks() {
    let f = Fixture::new();
    f.raw().execute_batch("INSERT INTO merge_operation(operation,token,touched) VALUES(1,zeroblob(16),0); INSERT INTO merge_record(operation,kind,key,value) VALUES(1,999,zeroblob(32),X'0102')").unwrap();
    clean(&f.audit(true));
    f.raw()
        .execute_batch("DELETE FROM merge_operation")
        .unwrap();
    failed(&f.audit(true), "store.merge.references");
}
