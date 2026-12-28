//! The `workspace` family. Windows exposes only the five controller calls.
//! The nine Unix calls each have one file (call surface 2.0;
//! `doctor`, Ephemeral-AI-Lab/layerfs#829).
#[cfg(unix)]
mod cancel;
#[cfg(unix)]
mod changes;
mod commit;
#[cfg(unix)]
mod doctor;
#[cfg(unix)]
mod exec;
#[cfg(unix)]
mod list;
mod mount;
#[cfg(windows)]
mod rename;
mod status;
mod unmount;

#[cfg(windows)]
use crate::dispatch::table::CONTROLLER;
use crate::dispatch::Calls;

/// Its calls, in the order help lists them.
pub(crate) fn calls() -> Calls {
    &[
        #[cfg(unix)]
        list::CALL,
        mount::CALL,
        #[cfg(windows)]
        rename::CALL,
        #[cfg(unix)]
        exec::CALL,
        #[cfg(unix)]
        cancel::CALL,
        commit::CALL,
        unmount::CALL,
        status::CALL,
        #[cfg(unix)]
        changes::CALL,
        #[cfg(unix)]
        doctor::CALL,
    ]
}
