//! `commit.get`: one Commit of the project, by id, prefix or attempt.
use crate::families::args::{invalid, project, Answer};
use crate::history::{listing, resolve};
use crate::StoreService;
use layerfs_protocol::sdk::SdkValue;

/// Both selectors apply the same optional Branch history check.
pub fn get(service: &StoreService, args: &SdkValue) -> Answer {
    let stack = project(service, args)?;
    let saved = match (args.get_text("commit"), args.get_text("attempt")) {
        (Some(id), None) => resolve::commit(&service.store, &stack, id)?,
        (None, Some(key)) => resolve::attempt(&service.store, &stack, key)?,
        _ => return Err(invalid("give exactly one of commit or attempt")),
    };
    listing::commit(&service.store, &stack, &saved, args.get_text("branch"))
}
