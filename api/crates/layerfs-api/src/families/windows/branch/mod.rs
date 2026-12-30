//! Native Windows branch calls.
mod fork;

use crate::dispatch::Calls;

pub(super) fn calls() -> Calls {
    &[fork::CALL]
}
