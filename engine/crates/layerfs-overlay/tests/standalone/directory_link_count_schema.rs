//! Acceptance (layerfs-project#469 Step 5): a freshly created Workspace
//! overlay has no child-directory count. `fs_inode` holds no `subdirs`
//! column or CHECK, while `entries` (the exact visible child bindings that
//! decide `rmdir`'s non-empty refusal) and its CHECK are kept. The overlay is
//! created, closed through the public API, and its file read back with SQLite.
use layerfs_overlay::{Overlay, ProfileConfig};
use rusqlite::{Connection, OpenFlags};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "layerfs-overlay-dirlinks-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        drop(std::fs::remove_dir_all(&path));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

#[test]
fn directory_link_count_cases_overlay_schema_has_no_subdirs() {
    let temp = Temp::new();
    let path = temp.0.join("overlay.sqlite");
    let overlay = Overlay::create(&path, ProfileConfig::default()).unwrap();
    overlay.close_database().unwrap();

    let sql = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let columns: Vec<String> = sql
        .prepare("SELECT name FROM pragma_table_info('fs_inode')")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        !columns.iter().any(|column| column == "subdirs"),
        "fs_inode must not keep a child-directory count: {columns:?}"
    );
    assert!(
        columns.iter().any(|column| column == "entries"),
        "fs_inode keeps the entries count rmdir depends on: {columns:?}"
    );
    let table: String = sql
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='fs_inode'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!table.contains("subdirs"), "{table}");
    assert!(
        table.contains("CHECK(entries>=0 AND (kind=2 OR entries=0))"),
        "the entries CHECK stays: {table}"
    );
    // No other overlay table or index mentions a child-directory count.
    let mentions: i64 = sql
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE sql LIKE '%subdirs%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mentions, 0);
}
