//! `file.cp`.
use crate::families::args::{commit_single, Answer};
use crate::StoreService;
use layerfs_protocol::sdk::SdkValue;

/// `cp(from, to, { branch })`: one Commit copying a path, recursively.
pub fn cp(service: &StoreService, args: &SdkValue) -> Answer {
    commit_single(service, args, "cp")
}
