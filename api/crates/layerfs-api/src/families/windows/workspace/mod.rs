//! Controller calls for the native Windows NFS route.
mod commit;
mod mount;
mod rename;
mod status;
mod unmount;

use crate::dispatch::table::CONTROLLER;
use crate::dispatch::Calls;

pub(super) fn calls() -> Calls {
    &[
        mount::CALL,
        rename::CALL,
        commit::CALL,
        unmount::CALL,
        status::CALL,
    ]
}
