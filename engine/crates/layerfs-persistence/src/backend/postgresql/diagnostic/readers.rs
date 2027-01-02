//! Three connection-owning PostgreSQL peers import the coordinator's snapshot.
use super::super::session::{driver::Driver, transaction::Transaction};
use crate::backend::{error::BackendError, seam::Param, Mechanics};
use crate::diagnostic::pipeline::{FatalState, PeerJob, PeerState, Pipeline};
use crate::diagnostic::view::{self, RunContent, View};
use crate::diagnostic::{reader::Reader, shared::SharedContext, Options};
use std::sync::{atomic::AtomicBool, mpsc, Arc};

const PG_READERS: usize = 3;

pub(crate) fn with_readers(
    tx: &Transaction<'_>,
    ceiling: i64,
    options: Options<'_>,
    shared: Option<SharedContext>,
    run: &mut RunContent<'_>,
) -> Result<(), BackendError> {
    let Some(dial) = tx.diagnostic_peer() else {
        return view::local_pipeline(tx, ceiling, options, shared, run);
    };
    options.check()?;
    let policy = tx.policy().map_err(|_| BackendError::Integrity)?;
    let rows = tx.query(
        "SELECT pg_catalog.pg_export_snapshot()",
        Vec::<Param>::new(),
    )?;
    let snapshot: String = rows.first().ok_or(BackendError::Integrity)?.get(0)?;
    if snapshot.is_empty()
        || snapshot.len() > 64
        || !snapshot.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err(BackendError::Integrity);
    }
    let begin = format!(
        "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET TRANSACTION SNAPSHOT '{snapshot}'; SET LOCAL search_path TO {}",
        tx.schema,
    );
    std::thread::scope(|scope| {
        let stopped = Arc::new(AtomicBool::new(false));
        let fatal = FatalState::new(stopped.clone());
        struct StopGuard<'a>(&'a FatalState);
        impl Drop for StopGuard<'_> {
            fn drop(&mut self) {
                self.0.stop();
            }
        }
        let _stop = StopGuard(&fatal);
        let mut workers: Vec<std::thread::ScopedJoinHandle<'_, Result<(), BackendError>>> =
            Vec::with_capacity(PG_READERS);
        let mut inboxes = Vec::with_capacity(PG_READERS);
        for index in 0..PG_READERS {
            let (send, jobs) = mpsc::sync_channel::<PeerJob>(1);
            let (dial, stopped, peer_fatal, peer_shared) = (
                dial.clone(),
                stopped.clone(),
                Arc::clone(&fatal),
                shared.clone(),
            );
            let (begin, schema) = (&begin, tx.schema);
            let spawned = std::thread::Builder::new()
                .name(format!("verify-pg-{index}"))
                .spawn_scoped(scope, move || {
                    struct PanicGuard<'f>(&'f FatalState, bool);
                    impl Drop for PanicGuard<'_> {
                        fn drop(&mut self) {
                            if !self.1 {
                                self.0.fail(BackendError::Unknown);
                            }
                        }
                    }
                    let mut guard = PanicGuard(&peer_fatal, false);
                    let outcome = (|| {
                        options.check()?;
                        let client = Driver::connect_peer(dial, options.deadline, stopped)?;
                        Transaction::imported(client, schema, begin, |tx| {
                            let reader = Reader::with_shared(
                                tx.content(),
                                policy,
                                ceiling,
                                options,
                                peer_shared,
                            )
                            .map_err(|_| BackendError::Integrity)?;
                            let mut state = PeerState::new(&reader, Arc::clone(&peer_fatal));
                            for job in jobs {
                                if peer_fatal.is_failed() {
                                    break;
                                }
                                options.check()?;
                                job(&mut state, options);
                            }
                            Ok(())
                        })
                    })();
                    if let Err(error) = outcome {
                        peer_fatal.fail(error);
                    }
                    guard.1 = true;
                    outcome
                });
            match spawned {
                Ok(worker) => {
                    inboxes.push(send);
                    workers.push(worker);
                }
                Err(_) => {
                    fatal.fail(BackendError::Capacity);
                    drop(inboxes);
                    workers.into_iter().for_each(|w| {
                        let _ = w.join();
                    });
                    return Err(BackendError::Capacity);
                }
            }
        }
        let mut pipeline = Pipeline::remote(options, inboxes, Arc::clone(&fatal));
        let result = run(&mut pipeline);
        drop(pipeline);
        if result.is_err() || fatal.is_failed() {
            fatal.stop_and_drain(&workers);
        }
        let mut failure = fatal.error();
        for worker in workers {
            if let Err(err) = worker.join().unwrap_or(Err(BackendError::Unknown)) {
                if failure.is_none()
                    || failure == Some(BackendError::Cancelled)
                    || err == BackendError::Unknown
                {
                    failure = Some(err);
                }
            }
        }
        match (result, failure) {
            (_, Some(BackendError::Unknown)) => Err(BackendError::Unknown),
            // Preserve the originating peer refusal instead of a cancel symptom.
            (Err(BackendError::Closed | BackendError::Cancelled), Some(err))
                if err != BackendError::Cancelled =>
            {
                Err(err)
            }
            (Err(err), _) | (Ok(()), Some(err)) => Err(err),
            (Ok(()), None) => Ok(()),
        }
    })
}
