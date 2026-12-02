//! `layerfs sandbox gc --trigger`: design D's hidden trigger word (#848
//! §7.13). It is not a call of the table: it never appears in `help`, and only
//! the exact three words reach it (anything else falls to the shell's `USAGE`
//! == 2 path and scans nothing).
//!
//! Its exit code reports whether this invocation kept its contract, never
//! whether there was something to collect: 0 with exactly one `scan` line
//! (the scan ran), 0 with exactly one `left` line (this invocation did not
//! scan: the lock is held, its owner could not be written, or the marker
//! folder cannot be made), and 125 when not even that line can be written
//! (the log cannot be opened). `USAGE` == 2 belongs to the shell, not here.
use crate::run::REFUSED;
use layerfs_sandbox::lifecycle::trigger::{self, Run};
use std::process::ExitCode;

/// Runs one trigger invocation on the home in this process's LayerFS root.
pub fn main() -> ExitCode {
    let home = match layerfs_home::disk::root::home(None) {
        Ok(home) => home,
        Err(refusal) => return crate::output::refusal(&refusal, false, false),
    };
    match trigger::run(&home) {
        Run::Scanned | Run::Left => ExitCode::SUCCESS,
        Run::Refused => ExitCode::from(REFUSED),
    }
}
