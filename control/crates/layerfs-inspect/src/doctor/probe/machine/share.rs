//! `machine.allow_other`, on the host machine of a WSL2 Linux (#1207):
//! Windows programs reach WSL files through `\\wsl.localhost`, whose server
//! runs as root and enters a host mount only when the mount was made with
//! `--allow-other`, which `fusermount3` grants an ordinary user only when
//! `/etc/fuse.conf` holds `user_allow_other`. A notice, never an error: a
//! default host mount needs no setting. Off WSL, or with the setting, it
//! says nothing. Nothing is written.
use crate::doctor::verdict::{Status, Verdict};
use layerfs_os::share::{ADD_USER_ALLOW_OTHER, FUSE_CONF, USER_ALLOW_OTHER};
use layerfs_protocol::sdk::SdkValue;
use std::io;

/// The check.
pub const ALLOW_OTHER: &str = "machine.allow_other";

/// This host's finding: [`finding`] of whether it is WSL and what its
/// `/etc/fuse.conf` says.
#[cfg(target_os = "linux")]
pub fn check() -> Option<Verdict> {
    use layerfs_os::share::{allows_other_here, wsl};
    if !wsl() {
        return None;
    }
    finding(true, allows_other_here())
}
/// Only Linux has host FUSE mounts.
#[cfg(not(target_os = "linux"))]
pub fn check() -> Option<Verdict> {
    None
}

/// A notice when this is WSL (`wsl`) and `/etc/fuse.conf`, as `allowed`
/// read it, does not hold `user_allow_other`; `None` otherwise.
pub fn finding(wsl: bool, allowed: io::Result<bool>) -> Option<Verdict> {
    if !wsl {
        return None;
    }
    let (setting, read, fix) = match allowed {
        Ok(true) => return None,
        Ok(false) => (
            "absent",
            None,
            format!("add it with `{ADD_USER_ALLOW_OTHER}` if you want that"),
        ),
        // The commands read the file as the caller: on a file the caller
        // cannot read they would append blind and could join the line to an
        // unended last one (#1227). The daemon refuses such a file anyway.
        Err(error) => (
            "unreadable",
            Some(error.to_string()),
            "if you want that, first make it readable to this user: the daemon reads it before \
             such a mount"
                .to_owned(),
        ),
    };
    let message = format!(
        "Windows programs cannot open this host's mounts through \\\\wsl.localhost: that needs \
         `workspace mount --host --allow-other`, which needs the line `{USER_ALLOW_OTHER}` in \
         {FUSE_CONF} (now {setting}); {fix}"
    );
    let evidence = SdkValue::map([
        ("path", SdkValue::text(FUSE_CONF)),
        ("user_allow_other", SdkValue::text(setting)),
        ("error", SdkValue::opt_text(read)),
    ]);
    Some(Verdict::found(Status::Notice, ALLOW_OTHER, message).evidence(evidence))
}
