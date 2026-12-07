//! Teardown profile reporting for NFS exports when `LAYERFS_NFS_PROFILE=1`.
use layerfs_nfs::{Released, Server};
use layerfs_store_service::store::Store;

/// Prints export, overlay SQL/payload, and Store/Storage diagnostics to stderr
/// when profiling is enabled.
pub(super) fn report(
    owner: &crate::OwnerClient,
    store: &Store,
    server: &Server,
    released: &Released,
) {
    let Some(report) = server.profile_report() else {
        return;
    };
    eprint!("{report}");
    eprintln!("--- RELEASED ---\n  {released:?}");
    if let Ok(owner_work) = owner.diagnostics() {
        let sql = owner_work.sql_foreground.total();
        eprintln!(
            "--- OVERLAY SQL ---\n  total: attempts={} execs={} rows_ret={} rows_chg={} blob_bytes={} vm_steps={} elapsed_ms={:.2}",
            sql.attempts,
            sql.executions,
            sql.rows_returned,
            sql.rows_changed,
            sql.returned_blob_bytes,
            sql.vm_steps,
            sql.elapsed_ns as f64 / 1e6
        );
        let names = [
            "Startup", "Begin", "Commit", "Rollback", "Inode", "DirEntry", "Payload", "Frontier",
            "Capture", "OpRecord", "Explain", "Reclaim",
        ];
        for (name, st) in names
            .iter()
            .zip(owner_work.sql_foreground.statements.iter())
        {
            if st.attempts > 0 {
                eprintln!(
                    "    {:<10} attempts={:<8} rows_ret={:<8} rows_chg={:<8} blob_bytes={:<12} elapsed_ms={:.2}",
                    name,
                    st.attempts,
                    st.rows_returned,
                    st.rows_changed,
                    st.returned_blob_bytes,
                    st.elapsed_ns as f64 / 1e6
                );
            }
        }
        eprintln!(
            "--- OVERLAY PAYLOAD ---\n  {:?}",
            owner_work.payload_foreground
        );
    }
    if let Ok(cache) = store.cache_work() {
        eprintln!("--- STORE CACHE ---\n  {cache:?}");
    }
    eprintln!("--- STORE READ ---\n  {:?}", store.read_work());
    for idx in 0..8 {
        if let Some(st_diag) = store.reader_storage_diagnostics(idx) {
            eprintln!("--- STORAGE READER {idx} ---\n  {st_diag:?}");
        }
    }
    eprintln!("=== END LAYERFS_NFS_PROFILE ===");
}
