//! Native Windows project calls.
mod init;

use crate::dispatch::Calls;

pub(super) fn calls() -> Calls {
    &[init::CALL]
}
