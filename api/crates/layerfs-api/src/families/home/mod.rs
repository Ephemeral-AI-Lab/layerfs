//! The `home` family: setting the home up on purpose (`init`), reading its
//! state and what this build would use with it without changing anything
//! (`get`), its call log (`log`, `clear_log`; #659), read and cleared in
//! the caller's process, its doctor, and moving it (`move`). `init` opens
//! the home itself to say what it did; `get`, `doctor` and `move` never
//! open it. What earlier runs left behind has no call: LayerFS removes it
//! itself (spec v20).
#[cfg(unix)]
mod clear_log;
#[cfg(unix)]
mod doctor;
pub(crate) mod get;
mod init;
#[cfg(unix)]
mod log;
#[cfg(unix)]
mod r#move;

use crate::dispatch::Calls;
#[cfg(unix)]
pub(crate) use get::build;

/// Its calls, in the order help lists them.
pub(crate) fn calls() -> Calls {
    &[
        init::CALL,
        get::CALL,
        #[cfg(unix)]
        log::CALL,
        #[cfg(unix)]
        clear_log::CALL,
        #[cfg(unix)]
        doctor::CALL,
        #[cfg(unix)]
        r#move::CALL,
    ]
}
