//! The `home` family: setting the home up on purpose (`init`), reading its
//! state and what this build would use with it without changing anything
//! (`get`), its call log (`log`, `clear_log`; #659), read and cleared in
//! the caller's process, its doctor, and moving it (`move`). `init` opens
//! the home itself to say what it did; `get`, `doctor` and `move` never
//! open it. What earlier runs left behind has no call: LayerFS removes it
//! itself (spec v20).
mod clear_log;
mod doctor;
pub(crate) mod get;
mod init;
mod log;
mod r#move;

pub(crate) use get::build;

calls! {
    init::CALL => Direct, Immediate;
    get::CALL => Direct, Immediate;
    log::CALL => Direct, Immediate;
    clear_log::CALL => Direct, Immediate;
    doctor::CALL => Direct, Cancellable;
    r#move::CALL => Direct, Immediate;
}
