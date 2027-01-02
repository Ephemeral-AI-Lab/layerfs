//! The import tables and merge-working-state checks in the pinned audit view.
use super::{
    super::{emit, view::View, Observation, Options, Outcome},
    catalog::{check, count},
};
use crate::backend::error::BackendError;

pub(super) fn run(
    view: &dyn View,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let tables = [
        view.has_table("init_operation")?,
        view.has_table("init_entry")?,
        view.has_table("init_host_file")?,
    ];
    if tables.iter().any(|v| *v) && !tables.iter().all(|v| *v) {
        emit(
            observer,
            "store.acquisition.schema",
            Outcome::Fail,
            "partial acquisition table set",
        );
    } else if tables[0] {
        // Nothing reads or writes these rows since layerfs-project#544.
        options.check()?;
        let rows = count(
            view,
            "SELECT (SELECT count(*) FROM init_operation)+(SELECT count(*) FROM init_entry)\
             +(SELECT count(*) FROM init_host_file)",
        )?;
        emit(
            observer,
            "store.acquisition.rows",
            Outcome::Pass,
            format!("{rows} import rows left by an older version; nothing reads them"),
        );
    } else {
        emit(
            observer,
            "store.acquisition",
            Outcome::Skipped,
            "this schema has no acquisition working tables",
        );
    }
    merge(view, options, observer)
}
fn merge(
    view: &dyn View,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let owner = view.has_table("merge_operation")?;
    let records = view.has_table("merge_record")?;
    if owner != records {
        emit(
            observer,
            "store.merge.schema",
            Outcome::Fail,
            "partial persisted merge-working table set",
        );
        return Ok(());
    }
    if !owner {
        emit(observer,"store.merge",Outcome::Skipped,"no persisted merge-working tables in this Store schema; another PostgreSQL session's private temporary tables are outside this Store view");
        return Ok(());
    }
    for(id,sql,problem)in[
        ("store.merge.owner","SELECT count(*) FROM merge_operation WHERE operation<1 OR blob_length(token)!=16 OR touched<0","malformed merge-working owners"),
        ("store.merge.records","SELECT count(*) FROM merge_record WHERE operation<1 OR kind<0 OR kind>4294967295 OR blob_length(key)!=32 OR blob_length(value) NOT BETWEEN 0 AND 65536","malformed merge-working keys or values beyond the existing 64KiB apply envelope"),
        ("store.merge.references","SELECT count(*) FROM merge_record r LEFT JOIN merge_operation o ON o.operation=r.operation WHERE o.operation IS NULL","merge-working records without their owner"),
    ]{check(view,options,observer,id,sql,problem)?;}
    emit(observer,"store.merge.values",Outcome::Pass,"merge values are opaque operation-private indexed records; structural size/key/owner contract checked without interpreting private algorithm state or expiring owners");
    Ok(())
}
