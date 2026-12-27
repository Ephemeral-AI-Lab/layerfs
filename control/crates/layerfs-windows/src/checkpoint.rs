//! Restore through the same daemon launcher as a new native mount.
use super::{channel, Home, Result};
pub fn restore(home: &Home, workspace: &str, token: &str, path: &str) -> Result<String> {
    let name = workspace
        .strip_prefix("host:")
        .ok_or("expected host:<name>")?;
    let plan = layerfs_daemon::windows::checkpoint_plan(home, name, token, path)?;
    channel::launch(
        home,
        &plan.id,
        &plan.branch,
        name,
        path,
        layerfs_daemon::windows::Origin::Checkpoint(&plan.token),
        plan.options,
    )
}
