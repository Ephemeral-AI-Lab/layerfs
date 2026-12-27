//! PostgreSQL checkers import the coordinator's snapshot before any read.
use super::super::session::{driver::Driver, transaction::Transaction};
use crate::{
    backend::{error::BackendError, seam::Param, Mechanics},
    diagnostic::{
        pipeline::{self, Job, Pipeline},
        view::{self, RunContent, View},
        Options,
    },
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

const READERS: usize = 3;

pub(crate) fn with_readers(
    tx: &Transaction<'_>,
    ceiling: i64,
    options: Options<'_>,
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
    std::thread::scope(|scope| {
        let stopped = Arc::new(AtomicBool::new(false));
        struct Stop(Arc<AtomicBool>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let stop = Stop(stopped.clone());
        let mut workers = Vec::with_capacity(READERS);
        let mut senders = Vec::with_capacity(READERS);
        for index in 0..READERS {
            let (send, jobs) = mpsc::sync_channel::<Job>(1);
            let dial = dial.clone();
            let stopped = stopped.clone();
            let begin = &begin;
            let schema = tx.schema;
            let blobs = tx.blobs;
            let worker = std::thread::Builder::new()
                .name(format!("verify-pg-{index}"))
                .spawn_scoped(scope, move || {
                    options.check()?;
                    let client = Driver::connect_peer(dial, options.deadline, stopped)?;
                    Transaction::imported(client, blobs, schema, begin, |reader| {
                        pipeline::worker(reader.content(), policy, ceiling, options, jobs, || {})
                    })
                })
                .map_err(|_| BackendError::Capacity)?;
            senders.push(send);
            workers.push(worker);
        }
        let mut pipeline = Pipeline::remote(options, senders);
        let result = run(&mut pipeline);
        drop(pipeline);
        // A coordinator or reader failure must also release any SQL its
        // siblings were running. Normal completion closes the job queues.
        if result.is_err() {
            stopped.store(true, Ordering::Relaxed);
        }
        let mut failure = None;
        for worker in workers {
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
