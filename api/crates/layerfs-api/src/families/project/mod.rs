//! The `project` family: one file per call.
mod delete;
mod doctor;
mod export;
mod get;
mod hide_path;
mod init;
mod list;
mod stats;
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
        delete::CALL,
        hide_path::CALL,
    ]
}
