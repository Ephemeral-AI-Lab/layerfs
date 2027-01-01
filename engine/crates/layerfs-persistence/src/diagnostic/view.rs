//! Borrowed database mechanics: inventory and decoding share this exact view.
use super::{
    pipeline::Pipeline,
    reader::{LocationRows, ObjectReads, PackRequest, PackResults},
    Options,
};
use crate::backend::error::BackendError;
use crate::backend::seam::{Param, Record};
use crate::backend::{HistoryStatements, Mechanics};
use layerfs_content::ObjectId;
use layerfs_storage::{
    location::{InodeValueRow, ObjectLocation, SignatureRow},
    port::PersistenceError,
};

pub(crate) type RunContent<'a> = dyn FnMut(&mut Pipeline<'_>) -> Result<(), BackendError> + 'a;

pub(crate) trait View: Mechanics + HistoryStatements {
    fn pipeline(
        &self,
        ceiling: i64,
        options: Options<'_>,
        shared: Option<super::shared::SharedContext>,
        run: &mut RunContent<'_>,
    ) -> Result<(), BackendError>;
    fn content(&self) -> &dyn ObjectReads;
    fn object_inventory(
        &self,
        options: Options<'_>,
        page: &mut dyn FnMut(Vec<Record>) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let mut after = Vec::new();
        loop {
            options.check()?;
            let rows = self.query(
                "SELECT object_id,pack_id,role,canonical_length FROM object_location
                 WHERE blob_length(object_id)=32 AND object_id>?1 ORDER BY object_id LIMIT 4096",
                vec![Param::Bytes(after)],
            )?;
            let Some(last) = rows.last() else {
                return Ok(());
            };
            after = last.get(0)?;
            page(rows)?;
        }
    }
    fn has_table(&self, name: &str) -> Result<bool, BackendError>;
    fn query(&self, sql: &str, params: Vec<Param>) -> Result<Vec<Record>, BackendError>;
}

impl View for crate::backend::Transaction<'_> {
    fn pipeline(
        &self,
        ceiling: i64,
        options: Options<'_>,
        _shared: Option<super::shared::SharedContext>,
        run: &mut RunContent<'_>,
    ) -> Result<(), BackendError> {
        local_pipeline(self, ceiling, options, run)
    }
    fn content(&self) -> &dyn ObjectReads {
        self
    }
    fn has_table(&self, name: &str) -> Result<bool, BackendError> {
        Ok(self
            .query(
                "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name=?1",
                vec![Param::Text(name.to_owned())],
            )?
            .first()
            .ok_or(BackendError::Integrity)?
            .get::<i64>(0)?
            != 0)
    }
    fn query(&self, sql: &str, params: Vec<Param>) -> Result<Vec<Record>, BackendError> {
        self.query(&adapt(sql, true), params)
    }
}

impl View for crate::backend::postgresql::session::transaction::Transaction<'_> {
    fn pipeline(
        &self,
        ceiling: i64,
        options: Options<'_>,
        shared: Option<super::shared::SharedContext>,
        run: &mut RunContent<'_>,
    ) -> Result<(), BackendError> {
        crate::backend::postgresql::diagnostic::readers::with_readers(
            self, ceiling, options, shared, run,
        )
    }
    fn content(&self) -> &dyn ObjectReads {
        self
    }
    fn object_inventory(
        &self,
        options: Options<'_>,
        page: &mut dyn FnMut(Vec<Record>) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        options.check()?;
        // One cursor walks the locators in the order of the unique
        // `object_location_object_id` key, a page at a time, skipping none.
        self.batch(
            "DECLARE layerfs_verify_inventory NO SCROLL CURSOR FOR
             SELECT object_id,pack_id,role::bigint,canonical_length::bigint FROM object_location
             WHERE octet_length(object_id)=32
             ORDER BY object_id",
        )?;
        loop {
            options.check()?;
            let rows = self.query(
                "FETCH FORWARD 4096 FROM layerfs_verify_inventory",
                Vec::new(),
            )?;
            if rows.is_empty() {
                return self.batch("CLOSE layerfs_verify_inventory");
            }
            page(rows)?;
        }
    }
    fn has_table(&self, name: &str) -> Result<bool, BackendError> {
        Ok(self.query("SELECT count(*) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=current_schema() AND c.relname=$1 AND c.relkind IN ('r','p')",vec![Param::Text(name.to_owned())])?.first().ok_or(BackendError::Integrity)?.get::<i64>(0)?!=0)
    }
    fn query(&self, sql: &str, params: Vec<Param>) -> Result<Vec<Record>, BackendError> {
        // Diagnostic statements use numbered SQLite parameters. PostgreSQL's
        // schema is checked by Settings and set locally in this transaction.
        let mut sql = sql.to_owned();
        for index in (1..=16).rev() {
            sql = sql.replace(&format!("?{index}"), &format!("${index}"));
        }
        self.query(&adapt(&sql, false), params)
    }
}

pub(crate) fn local_pipeline(
    view: &dyn View,
    ceiling: i64,
    options: Options<'_>,
    run: &mut RunContent<'_>,
) -> Result<(), BackendError> {
    let policy = view.policy().map_err(|_| BackendError::Integrity)?;
    Pipeline::local(view, policy, ceiling, options, run)
}

macro_rules! object_reads {
    ($ty:ty, $located:path, $packs:path, $values:expr, $bulk_values:expr) => {
        impl ObjectReads for $ty {
            fn locate_rows(&self, ids: &[ObjectId]) -> LocationRows {
                $located(self, ids)
            }
            fn location(&self, id: &ObjectId) -> Result<Option<ObjectLocation>, PersistenceError> {
                Mechanics::location(self, id)
            }
            fn packs(&self, requests: &[PackRequest], options: Options<'_>) -> PackResults {
                $packs(self, requests, options)
            }
            fn inode_values(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError> {
                let mut rows = Vec::new();
                $values(self, ids, &mut rows)?;
                Ok(rows)
            }
            fn inode_values_bulk(
                &self,
                ids: &[u32],
            ) -> Result<Vec<InodeValueRow>, PersistenceError> {
                let mut rows = Vec::new();
                $bulk_values(self, ids, &mut rows)?;
                Ok(rows)
            }
            fn signatures(&self) -> Result<Vec<SignatureRow>, PersistenceError> {
                let mut rows = Vec::new();
                Mechanics::signatures(self, &mut rows)?;
                Ok(rows)
            }
        }
    };
}

object_reads!(
    crate::backend::Transaction<'_>,
    crate::backend::metadata_locations::diagnostic_rows,
    super::reader::packs_one_at_a_time,
    Mechanics::inode_values,
    Mechanics::inode_values
);
// PostgreSQL reuses Transaction's existing 16 MiB two-generation HeldBlocks
// cache across diagnostic inode-value reads. Project verify uses ahead = 0
// so it never touches unreachable blocks; whole-Store verify (after blocks())
// uses ahead = 8192 (<= SharedValues generation size 16384) to load contiguous blocks.
object_reads!(
    crate::backend::postgresql::session::transaction::Transaction<'_>,
    crate::backend::postgresql::metadata::locations::diagnostic_rows,
    crate::backend::postgresql::diagnostic::content::packs,
    |tx, ids, rows| Mechanics::inode_values_ahead(tx, ids, 0, rows),
    |tx, ids, rows| Mechanics::inode_values_ahead(tx, ids, 8192, rows)
);

// These markers deliberately distinguish portable BLOB widths from text bytes.
// SQLite length(TEXT) stops at NUL and counts characters; never use it as a
// pre-extraction memory guard. PostgreSQL bytea already enforces storage class.
fn adapt(sql: &str, sqlite: bool) -> String {
    let mut sql = sql.to_owned();
    for (marker, blob) in [("blob_length(", true), ("byte_length(", false)] {
        while let Some(start) = sql.find(marker) {
            let from = start + marker.len();
            let end = sql[from..]
                .find(')')
                .map(|i| from + i)
                .expect("diagnostic scalar column marker");
            let field = &sql[from..end];
            let value = if sqlite {
                if blob {
                    format!("(CASE WHEN {field} IS NULL THEN NULL WHEN typeof({field})='blob' THEN length(CAST({field} AS BLOB)) ELSE -1 END)")
                } else {
                    format!("length(CAST({field} AS BLOB))")
                }
            } else {
                format!("octet_length({field})")
            };
            sql.replace_range(start..=end, &value);
        }
    }
    sql
}
