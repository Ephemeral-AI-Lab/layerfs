use layerfs_persistence::{
    diagnostic::{scratch::Scratch, Options},
    internals::BackendError,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[test]
fn cancellation_between_statements_interrupts_the_next_scan() {
    let mut scratch = Scratch::new().unwrap();
    let stop = AtomicBool::new(false);
    let options = Options {
        cancelled: Some(&stop),
        ..Options::default()
    };
    let result = scratch.observe(options, |scratch| {
        scratch.as_ref().execute_batch("SELECT 1").unwrap();
        stop.store(true, Ordering::Relaxed);
        // Synchronize on the actual idle interrupt, not a guessed sleep.
        let end = Instant::now() + Duration::from_secs(5);
        while !scratch.as_ref().is_interrupted() {
            assert!(Instant::now() < end, "watcher did not interrupt");
            std::thread::yield_now();
        }
        // Starting a statement clears an idle SQLite interrupt. Verify the
        // scan itself is cut, independently of observe's final flag check.
        let error = scratch
            .as_ref()
            .query_row(
                "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL
                 SELECT i+1 FROM seq WHERE i<1000000) SELECT sum(i) FROM seq",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        Ok(())
    });
    assert_eq!(result, Err(BackendError::Cancelled));
    scratch.as_ref().execute_batch("SELECT 1").unwrap();
}
