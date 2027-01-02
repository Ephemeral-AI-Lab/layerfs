//! Kernel callback entry and single owned reply attempts.
mod accounting;
mod callbacks;
pub mod coherence;
mod directory;
mod failure;
mod inline;
mod mutation;
mod plus;
mod reply;
mod state;
mod terminal;

pub use accounting::{Accounting, Disposal, Opcode, OpcodeWork, Timed, OPCODES};
pub use failure::{KernelInput, RequestFailure};
pub(crate) use layerfs_vfs::requests::phase::charge;
pub use layerfs_vfs::requests::phase::{Phase, PHASES};
pub use state::KernelFilesystem;
