//! The `project` family: one file per call.
mod checkout;
mod delete;
mod doctor;
mod export;
mod get;
mod hide_path;
mod init;
mod list;
mod stats;
mod sync;
mod verify;

use crate::dispatch::Calls;

/// Its calls, in the order help lists them.
pub(crate) fn calls() -> Calls {
    &[
        init::CALL,
        list::CALL,
        get::CALL,
        stats::CALL,
        doctor::CALL,
        verify::CALL,
        export::CALL,
        checkout::CALL,
        sync::CALL,
        delete::CALL,
        hide_path::CALL,
    ]
}
