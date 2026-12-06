//! SQLite engine checks on the original file, including its committed WAL.
use crate::backend::error::BackendError;
use crate::diagnostic::{emit, verify, Observation, Options, Outcome, Phase, Update};
use crate::SqliteHandles;
use layerfs_storage::port::PersistenceError;

impl SqliteHandles {
    /// Lists durable mount admissions in an identity-checked read transaction.
    pub fn diagnostic_mounts(
        &self,
        stack: Option<layerfs_history::LayerStackId>,
    ) -> Result<Vec<crate::diagnostic::MountHolder>, PersistenceError> {
        self.storage
            .session
            .run::<_, BackendError>(false, |tx| {
                crate::diagnostic::check::mounts::read(tx, stack)
            })
            .map_err(Into::into)
    }

    /// One bounded page of retained `done` operator-audit rows in an
    /// identity-checked read transaction. It changes no intent and never
    /// releases or settles one.
    pub fn diagnostic_done_audit(
        &self,
        page: u32,
        limit: u32,
    ) -> Result<crate::diagnostic::DoneAuditPage, PersistenceError> {
        self.storage
            .session
            .run::<_, BackendError>(false, |tx| {
                crate::diagnostic::check::mounts::done(tx, page, limit)
            })
            .map_err(Into::into)
    }

    /// Audits one project's data ([`super::project`]): everything main's
    /// head and each live Branch's head reach, in one read transaction,
    /// with nothing written to the Store. Problems stream to `observer`;
    /// `progress` hears `(done, total)` trees.
    pub fn diagnose_project(
        &self,
        stack: layerfs_history::LayerStackId,
        options: Options,
        observer: &mut dyn FnMut(Observation),
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<crate::diagnostic::ProjectCoverage, PersistenceError> {
        self.observed(options, |tx| {
            let ceiling = verify::ceiling(tx)?;
            crate::diagnostic::check::project::run(tx, ceiling, stack, options, observer, progress)
        })
    }

    /// Audits the original Store in one read transaction.
    pub fn diagnose(
        &self,
        options: Options,
        observer: &mut dyn FnMut(Observation),
    ) -> Result<(), PersistenceError> {
        self.verify(None, options, observer).map(drop)
    }

    /// Full Store audit or scoped project audit, in one read transaction. A
    /// false result indicates that the pinned Store has no such live project.
    pub fn verify(
        &self,
        project: Option<&str>,
        options: Options,
        observer: &mut dyn FnMut(Observation),
    ) -> Result<bool, PersistenceError> {
        self.observed(options, |tx| {
            if project.is_none() {
                Observation::update(observer, Update::Start(Phase::Physical), None);
                options.check()?;
            let pragma = if options.quick { "PRAGMA quick_check(100)" } else { "PRAGMA integrity_check(100)" };
            let rows = tx.query(pragma, vec![])?;
            let mut errors = 0;
            for row in rows {
                let message:String = row.get(0)?;
                if message != "ok" { errors+=1; emit(observer,"store.database.structure",Outcome::Fail,message); }
            }
            if errors == 0 { emit(observer,"store.database.structure",Outcome::Pass,if options.quick { "SQLite quick_check completed; uniqueness and index/table equivalence excluded" } else { "SQLite integrity_check completed" }); }
            else if errors >=100 { emit(observer,"store.database.structure.coverage",Outcome::Unknown,"SQLite engine error output reached limit 100; additional errors may exist"); }
            options.check()?;
            // Stream rather than collecting every foreign-key violation.
            let mut statement=tx.connection.prepare("PRAGMA foreign_key_check").map_err(crate::backend::sqlite::session::rows::error)?;
            let mut rows=statement.query([]).map_err(crate::backend::sqlite::session::rows::error)?;
            let mut violations=0u64;
            while let Some(row)=rows.next().map_err(crate::backend::sqlite::session::rows::error)? {
                options.check()?;
                violations+=1;
                let table:String=row.get(0).map_err(crate::backend::sqlite::session::rows::error)?;
                let parent:String=row.get(2).map_err(crate::backend::sqlite::session::rows::error)?;
                emit(observer,"store.database.foreign_keys",Outcome::Fail,format!("table {table} references absent row in {parent}"));
            }
            if violations==0 { emit(observer,"store.database.foreign_keys",Outcome::Pass,"SQLite foreign_key_check completed"); }
            drop(rows); drop(statement);
                Observation::update(observer, Update::End(Phase::Physical), None);
            }
            Observation::update(observer, Update::Start(Phase::Structural), None);
            // First data read pins the view before inventory and decoders run.
            let identity = tx.query("SELECT CASE WHEN typeof(catalog_incarnation)='integer' THEN catalog_incarnation END FROM history_meta WHERE id=1", vec![])?;
            let incarnation:i64 = match identity.first().ok_or(BackendError::Integrity).and_then(|row|row.get(0)) {
                Ok(value)=>value,
                Err(error)=>{
                    emit(observer,"store.identity",Outcome::Fail,"pinned catalog authority is missing or has a malformed incarnation storage class; dependent logical checks blocked; this does not establish content corruption");
                    return Err(error);
                }
            };
            emit(observer, "store.snapshot", Outcome::Pass, format!("SQLite read transaction pinned; catalog incarnation {incarnation}; committed WAL included; long scans retain WAL frames"));
            if let Err(error) = crate::backend::sqlite::diagnostic::schema::check(tx,self.storage.session.acquisition) {
                emit(observer,"store.schema",if error==BackendError::Integrity {Outcome::Fail}else{Outcome::Unknown},"SQLite schema/authority claims could not be verified against shipped definitions; no untrusted schema payload extracted; this does not establish content corruption");
                return Err(error);
            }
            let authority = tx.query("SELECT catalog_id,binding_key FROM history_meta WHERE id=1",vec![])?;
            let authority = authority.first().ok_or(BackendError::Integrity)?;
            let catalog:Vec<u8> = authority.get(0)?;
            let binding:Vec<u8> = authority.get(1)?;
            if catalog!=self.history.catalog_id.as_slice() || layerfs_history::CatalogId::derive(&binding).map_err(|_|BackendError::Integrity)?!=self.history.catalog_id || incarnation<=0 || incarnation as u64!=self.history.incarnation {
                emit(observer,"store.identity",Outcome::Fail,"pinned catalog identity/incarnation differs from admitted Store authority; dependent logical checks blocked; this does not establish content corruption");
                return Err(BackendError::Integrity);
            }
            emit(observer,"store.identity",Outcome::Pass,"pinned catalog identity, binding and incarnation match admitted Store authority");
            crate::backend::sqlite::schema::check(tx.connection,tx.work,(tx.layout(),self.storage.session.acquisition))?;
            let schema=tx.query("SELECT schema_source,schema_definition FROM history_meta WHERE id=1",vec![])?;
            let schema=schema.first().ok_or(BackendError::Integrity)?;
            if schema.get::<String>(0)?!=crate::backend::sqlite::schema::source((tx.layout(),self.storage.session.acquisition))||schema.get::<String>(1)?!=crate::backend::sqlite::schema::definition(tx.connection,tx.work)?{return Err(BackendError::Integrity);}
            emit(observer,"store.schema",Outcome::Pass,format!("SQLite application ID, schema version {}, table set and frozen schema definition checked in audit view",tx.schema_version()));
            if project.is_none() {
            for (table, sql) in crate::backend::sqlite::diagnostic::schema::type_checks(tx.layout(),self.storage.session.acquisition)? {
                options.check()?;
                emit(observer,"store.database.types.progress",Outcome::Pass,format!("checking declared storage classes in {table}"));
                let invalid = tx.query(&sql,vec![])?;
                if invalid.first().ok_or(BackendError::Integrity)?.get::<i64>(0)? != 0 {
                    emit(observer,"store.database.types",Outcome::Fail,format!("{table}: persisted column storage class violates the shipped declaration; dependent row decoding blocked"));
                    return Err(BackendError::Integrity);
                }
            }
            emit(observer,"store.database.types",Outcome::Pass,"persisted column storage classes checked against shipped declarations before inventory extraction");
            }
            verify::logical(tx, project, options, observer)
        })
    }

    fn observed<T>(
        &self,
        options: Options,
        body: impl FnOnce(
            &crate::backend::sqlite::session::transaction::Transaction<'_>,
        ) -> Result<T, BackendError>,
    ) -> Result<T, PersistenceError> {
        let interrupt = self
            .storage
            .session
            .state
            .lock()
            .map_err(|_| PersistenceError::Uncertain)?
            .connection
            .get_interrupt_handle();
        std::thread::scope(|scope| {
            let (done, ended) = std::sync::mpsc::channel::<()>();
            // admitted before the SQL runs: without the watcher no deadline or
            // cancel could cut the audit, so a thread the OS refuses is Capacity
            let watcher = if options.deadline.is_some() || options.cancelled.is_some() {
                Some(
                    std::thread::Builder::new()
                        .name("layerfs-sql-diag-watch".into())
                        .spawn_scoped(scope, move || loop {
                            if options.check().is_err() {
                                interrupt.interrupt();
                                break;
                            }
                            let wait = options.deadline.map_or(
                                std::time::Duration::from_millis(20),
                                |deadline| {
                                    deadline
                                        .saturating_duration_since(std::time::Instant::now())
                                        .min(std::time::Duration::from_millis(20))
                                },
                            );
                            match ended.recv_timeout(wait) {
                                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                    break
                                }
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            }
                        })
                        .map_err(|_| BackendError::Capacity)?,
                )
            } else {
                None
            };
            let result = self.storage.session.run::<_, BackendError>(false, |tx| {
                options.check()?;
                body(tx)
            });
            drop(done);
            if watcher.is_some_and(|thread| thread.join().is_err()) {
                return Err(PersistenceError::Uncertain);
            }
            result.map_err(Into::into)
        })
    }
}
