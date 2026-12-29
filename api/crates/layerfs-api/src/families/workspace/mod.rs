//! The `workspace` family: 9 calls, one file each (call surface 2.0;
//! `doctor`, Ephemeral-AI-Lab/layerfs#829).
mod cancel;
mod changes;
mod commit;
mod doctor;
mod exec;
mod list;
mod mount;
mod status;
mod unmount;

use crate::dispatch::Calls;

/// Its calls, in the order help lists them.
pub(crate) fn calls() -> Calls {
    &[
        list::CALL,
        mount::CALL,
        exec::CALL,
        cancel::CALL,
        commit::CALL,
        unmount::CALL,
        status::CALL,
        changes::CALL,
        doctor::CALL,
    ]
}
