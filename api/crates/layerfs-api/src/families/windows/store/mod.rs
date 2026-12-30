//! Native Windows store calls.
mod create;

use crate::dispatch::Calls;

pub(super) fn calls() -> Calls {
    &[create::CALL]
}
