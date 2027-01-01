//! The `sandbox` family: 8 calls, one file each (call surface 2.0;
//! `sandbox.close` is `sandbox remove`, `logs.sandbox` is `sandbox log`).
//! `tree` and `doctor` walk the same nodes (layerfs-project#227 D2). `get` also holds the small
//! helpers that answer a Sandbox's state and Workspaces under the rows'
//! names.
mod create;
mod doctor;
pub(crate) mod files;
mod get;
mod list;
pub(crate) mod log;
mod remove;
mod tree;

calls! {
    create::CALL => Direct, Immediate;
    list::CALL => Direct, Immediate;
    get::CALL => Direct, Immediate;
    remove::CALL => Direct, Immediate;
    files::CALL => Direct, Immediate;
    log::CALL => Direct, Immediate;
    tree::CALL => Direct, Immediate;
    doctor::CALL => Direct, Cancellable;
}
