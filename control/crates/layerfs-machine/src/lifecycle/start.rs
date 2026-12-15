//! `machine.start` (#535 P1): for UIs, which start a machine before they
//! use it and never rely on a list or get to start one (P4). It starts a
//! stopped machine and its worker and waits until it is ready; a machine
//! whose worker answers and is this build's answers at once, as does
//! built-in `native`. A call that had nothing to do answers `unchanged:
//! true` and records nothing (call surface 2.0); one that works records its
//! `op` and reports its phases. A worker that does not answer, or answers
//! and is of another build, is replaced by one started from the bundle,
//! and the Sandboxes on the machine are closed (one root, one build,
//! 2026-12-09: `closed`). A worker left as it is still closes the home's
//! records of the Sandboxes it no longer holds ([`Reach::Lost`]: a VM or
//! Engine restart that restarted it closed them on its side), named in
//! `closed`. `machine.stop` is `stop.rs`.
use super::boot::{bring_up, recorded};
use crate::{Closed, Reach, Related};
use layerfs_home::disk::with_field;
use layerfs_home::names::MachineName;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// What a start or a stop answers: `{ unchanged, outcome, machine }`.
/// `changed` is the word for what it did (`started`, `stopped`); a call
/// with nothing to do answers `unchanged: true`.
pub fn done(name: &str, changed: Option<&str>) -> SdkValue {
    SdkValue::map([
        ("unchanged", SdkValue::Bool(changed.is_none())),
        ("outcome", SdkValue::text(changed.unwrap_or("unchanged"))),
        ("machine", SdkValue::text(name)),
    ])
}

/// `answer` with what a close of the machine's Sandboxes did: `closed`,
/// always (empty when none was on it), and `left` when it says anything.
pub fn with_closed(answer: SdkValue, closed: &Closed) -> SdkValue {
    let texts = |items: &[String]| SdkValue::List(items.iter().map(SdkValue::text).collect());
    let answer = with_field(answer, "closed", texts(&closed.closed));
    match closed.left.is_empty() {
        true => answer,
        false => with_field(answer, "left", texts(&closed.left)),
    }
}

/// `machine.start(machine)`: the machine's worker answers its secret and
/// is this build's (`unchanged: true`; only the home's records of the
/// Sandboxes it no longer holds go, named in `closed` when there are any),
/// or the Sandboxes on the machine are closed and the machine and its
/// worker are started (under its `start.lock`) from the bundle and waited
/// for: `started`, with `closed`. A readiness wait, not a retry. Not
/// refused because Sandboxes or Workspaces are on the machine.
pub fn start(
    home: &Path,
    name: &MachineName,
    related: Related,
    events: &mut Events<'_>,
) -> Outcome {
    Ok(match bring_up(home, name, related, true, events)? {
        // a machine whose calls run in this process records no worker
        None if recorded(home, name)?.is_none() => done(name, None),
        None => {
            let lost = (related.close_on)(home, name, Reach::Lost, events)?;
            match lost.closed.is_empty() && lost.left.is_empty() {
                true => done(name, None),
                false => with_closed(done(name, None), &lost),
            }
        }
        Some(closed) => with_closed(done(name, Some("started")), &closed),
    })
}
