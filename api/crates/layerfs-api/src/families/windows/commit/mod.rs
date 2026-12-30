//! Both platforms use the same Commit lookup entry and result.
#[path = "../../commit/get.rs"]
mod get;

use crate::dispatch::Calls;

pub(super) fn calls() -> Calls {
    &[get::CALL]
}
