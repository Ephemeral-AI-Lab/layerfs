//! PostgreSQL checkers import the coordinator's snapshot before any read.
use super::super::session::{driver::Driver, transaction::Transaction};
use crate::{
    backend::{error::BackendError, seam::Param, Mechanics},
    diagnostic::{
        pipeline::{self, Pipeline, RemoteQueue},
        shared::{self, SharedContext},
        view::{self, RunContent, View},
        Options,
    },
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// Bounded peer connections importing the coordinator's read-only snapshot.
const PG_READERS: usize = 4;

pub(crate) fn with_readers(
    tx: &Transaction<'_>,
    ceiling: i64,
    options: Options<'_>,
    shared: Option<SharedContext>,
    run: &mut RunContent<'_>,
) -> Result<(), BackendError> {
    let Some(dial) = tx.diagnostic_peer() else {
        return view::local_pipeline(tx, ceiling, options, run);
    };
    options.check()?;
    let policy = tx.policy().map_err(|_| BackendError::Integrity)?;
    let rows = tx.query(
        "SELECT pg_catalog.pg_export_snapshot()",
        Vec::<Param>::new(),
    )?;
    let snapshot: String = rows.first().ok_or(BackendError::Integrity)?.get(0)?;
    // PostgreSQL's exported identifiers are ASCII hex components joined by
    // dashes. Check that grammar before using the literal in utility SQL.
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
    let cpu_count = shared::cpu_workers();
    std::thread::scope(|scope| {
        let stopped = Arc::new(AtomicBool::new(false));
        struct Stop(Arc<AtomicBool>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let stop = Stop(stopped.clone());
        let queue = RemoteQueue::new(stopped.clone(), shared);
        struct ShutdownGuard<'q> {
            queue: &'q RemoteQueue,
            active: bool,
            abort: bool,
        }
        impl Drop for ShutdownGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    self.queue.close_pipeline(self.abort);
                    self.queue.mark_cpu_done();
                }
            }
        }
        // Defused only once `run` returns normally and CPU workers are joined.
        // If `spawn_scoped` fails (`abort = false`) or `run` panics (`abort = true`),
        // already-spawned PG workers wake and exit instead of deadlocking thread::scope.
        let mut shutdown = ShutdownGuard {
            queue: &queue,
            active: true,
            abort: false,
        };
        // Spawn CPU workers before PG workers so no PG reader can observe
        // `active_cpu == 0` in `next_pg_work` and exit prematurely during startup.
        let mut cpu_workers = Vec::with_capacity(cpu_count);
        for index in 0..cpu_count {
            let worker_queue = Arc::clone(&queue);
            queue.register_cpu();
            let spawned = std::thread::Builder::new()
                .name(format!("verify-cpu-{index}"))
                .spawn_scoped(scope, move || {
                    struct CpuGuard(Arc<RemoteQueue>);
                    impl Drop for CpuGuard {
                        fn drop(&mut self) {
                            self.0.finish_cpu();
                        }
                    }
                    let _guard = CpuGuard(Arc::clone(&worker_queue));
                    pipeline::cpu_worker(&worker_queue, policy, ceiling, options)
                });
            let worker = match spawned {
                Ok(worker) => worker,
                Err(_) => {
                    queue.finish_cpu();
                    return Err(BackendError::Capacity);
                }
            };
            cpu_workers.push(worker);
        }
        let mut pg_workers = Vec::with_capacity(PG_READERS);
        for index in 0..PG_READERS {
            let dial = dial.clone();
            let stopped = stopped.clone();
            let worker_queue = Arc::clone(&queue);
            let begin = &begin;
            let schema = tx.schema;
            queue.register_pg();
            let spawned = std::thread::Builder::new()
                .name(format!("verify-pg-{index}"))
                .spawn_scoped(scope, move || {
                    struct PgGuard(Arc<RemoteQueue>);
                    impl Drop for PgGuard {
                        fn drop(&mut self) {
                            self.0.finish_pg();
                        }
                    }
                    let _guard = PgGuard(Arc::clone(&worker_queue));
                    let outcome = (|| {
                        options.check()?;
                        let client = Driver::connect_peer(dial, options.deadline, stopped)?;
                        Transaction::imported(client, schema, begin, |reader| {
                            pipeline::pg_fetcher(&worker_queue, reader.content(), options)
                        })
                    })();
                    if let Err(ref error) = outcome {
                        // Only set `stopped` on real cancellation so non-cancel errors
                        // like `Busy` (CONNECTION LIMIT) are never masked as `Cancelled`.
                        worker_queue.close_pipeline(*error == BackendError::Cancelled);
                    }
                    outcome
                });
            let worker = match spawned {
                Ok(worker) => worker,
                Err(_) => {
                    queue.finish_pg();
                    return Err(BackendError::Capacity);
                }
            };
            pg_workers.push(worker);
        }
        let mut pipeline = Pipeline::remote_pooled(options, Arc::clone(&queue));
        shutdown.abort = true;
        let result = run(&mut pipeline);
        let abort = result.is_err();
        shutdown.active = false;
        drop(pipeline);
        if abort {
            stopped.store(true, Ordering::Relaxed);
        }
        // Join CPU workers first so PostgreSQL readers stay alive to finish or
        // cancel any follow-up read already in flight.
        let mut failure = None;
        for worker in cpu_workers {
            let ended = worker.join().unwrap_or(Err(BackendError::Unknown));
            if let Err(error) = ended {
                if failure.is_none()
                    || failure == Some(BackendError::Cancelled)
                    || error == BackendError::Unknown
                {
                    failure = Some(error);
                }
            }
        }
        queue.mark_cpu_done();
        for worker in pg_workers {
            let ended = worker.join().unwrap_or(Err(BackendError::Unknown));
            if let Err(error) = ended {
                if failure.is_none()
                    || failure == Some(BackendError::Cancelled)
                    || error == BackendError::Unknown
                {
                    failure = Some(error);
                }
            }
        }
        drop(stop);
        match (result, failure) {
            (_, Some(BackendError::Unknown)) => Err(BackendError::Unknown),
            // A reader that failed admission closes its channels. Report
            // that originating refusal instead of the channel symptom.
            (Err(BackendError::Closed), Some(error)) if error != BackendError::Cancelled => {
                Err(error)
            }
            (Err(error), _) | (Ok(()), Some(error)) => Err(error),
            (Ok(()), None) => Ok(()),
        }
    })
}
