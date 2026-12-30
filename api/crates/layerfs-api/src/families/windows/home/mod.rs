//! Both home calls share their entry and implementation with Unix.
#[path = "../../home/get.rs"]
mod get;
#[path = "../../home/init.rs"]
mod init;

use crate::dispatch::Calls;

pub(super) fn calls() -> Calls {
    &[init::CALL, get::CALL]
}
