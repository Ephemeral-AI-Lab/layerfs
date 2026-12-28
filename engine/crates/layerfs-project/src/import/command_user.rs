//! The owner shown by a mounted Workspace on every host.

/// The user a mount shows as every file's owner: the one its Sandbox runs
/// commands as. The default is every Sandbox's but a native one's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandUser {
    /// Shown user id.
    pub uid: u32,
    /// Shown group id.
    pub gid: u32,
}
impl Default for CommandUser {
    fn default() -> Self {
        Self { uid: 501, gid: 20 }
    }
}
