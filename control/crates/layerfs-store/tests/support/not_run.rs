//! Says that a case, or one of its checks, did not run, and why
//! (layerfs-project#373 N5): the line format of the API tests'
//! `invariants::not_run`, which this crate's tests cannot include (layers
//! point down).
#![allow(dead_code)]
use std::io::Write;

/// One line `NOT_RUN <case>: <reason>` on the process's own standard
/// error, `<case>` the test's name. The harness keeps a passing case's
/// `eprintln!` output to itself; this line it does not, so a run shows
/// every skip beside the case's result and a lane counts them by the
/// `NOT_RUN ` prefix.
pub fn not_run(reason: &str) {
    let case = std::thread::current().name().unwrap_or("?").to_owned();
    let _ = writeln!(std::io::stderr(), "NOT_RUN {case}: {reason}");
}
