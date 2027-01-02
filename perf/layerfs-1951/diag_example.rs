//! Separate untimed diagnostic entry: built only by `copy_hardlinks.py` against
//! its diagnostic source copy (`cp_diag` counters), never timed.
#[path = "../tests/support/verify/round_trips.rs"]
mod rt;
#[path = "cp_bench_1951_common.rs"]
mod common;

fn overlay_diag(overlay_dir: &std::path::Path) -> String {
    let mut total_records = 0i64;
    let mut by_kind: std::collections::BTreeMap<i64, i64> = std::collections::BTreeMap::new();
    let mut cleanup_rows = 0i64;
    fn walk(d: &std::path::Path, f: &mut dyn FnMut(&std::path::Path)) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, f);
            } else if p.extension().map(|x| x == "sqlite").unwrap_or(false) {
                f(&p);
            }
        }
    }
    walk(overlay_dir, &mut |p| {
        if let Ok(conn) = rusqlite::Connection::open_with_flags(
            p,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let n: i64 = conn.query_row("SELECT count(*) FROM commit_record", [], |r| r.get(0)).unwrap_or(0);
            total_records += n;
            if let Ok(mut st) = conn.prepare("SELECT kind, count(*) FROM commit_record GROUP BY kind") {
                if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) {
                    for row in rows.flatten() {
                        *by_kind.entry(row.0).or_insert(0) += row.1;
                    }
                }
            }
            let c: i64 = conn.query_row("SELECT count(*) FROM cleanup_task", [], |r| r.get(0)).unwrap_or(0);
            cleanup_rows += c;
        }
    });
    let kinds: Vec<String> = by_kind.iter().map(|(k, n)| format!("{{\"kind\":{k},\"rows\":{n}}}")).collect();
    format!(
        "\"commit_record_rows\":{},\"commit_record_by_kind\":[{}],\"cleanup_task_rows\":{},{}",
        total_records,
        kinds.join(","),
        cleanup_rows,
        layerfs_store_service::cp_diag::snapshot_json(),
    )
}

fn main() {
    common::entry(Some(overlay_diag));
}
