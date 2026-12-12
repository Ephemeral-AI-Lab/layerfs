//! `machine.allow_other`, on the host machine of a WSL2 Linux (#1207):
//! Windows programs reach WSL files through `\\wsl.localhost`, whose server
//! runs as root and enters a host mount only when the mount was made with
//! `--allow-other`, which `fusermount3` grants an ordinary user only when
//! `/etc/fuse.conf` holds `user_allow_other`. A notice, never an error: a
//! default host mount needs no setting. Off WSL, or with the setting, it
//! says nothing. Nothing is written.
use crate::doctor::verdict::{Status, Verdict};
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
    const FUSE_CONF: &str = "/etc/fuse.conf";
    if !wsl {
        return None;
    }
    let (setting, read) = match allowed {
        Ok(true) => return None,
        Ok(false) => ("absent", None),
        Err(error) => ("unreadable", Some(error.to_string())),
    };
    let message = format!(
        "Windows programs cannot open this host's mounts through \\\\wsl.localhost: that needs \
         `workspace mount --host --allow-other`, which needs the line `user_allow_other` in \
         {FUSE_CONF} (now {setting}); add it with `echo user_allow_other | sudo tee -a {FUSE_CONF}` \
         if you want that"
    );
    let evidence = SdkValue::map([
        ("path", SdkValue::text(FUSE_CONF)),
        ("user_allow_other", SdkValue::text(setting)),
        ("error", SdkValue::opt_text(read)),
    ]);
    Some(Verdict::found(Status::Notice, ALLOW_OTHER, message).evidence(evidence))
}

#[cfg(test)]
mod tests {
    use super::{finding, ALLOW_OTHER};
    use crate::doctor::verdict::Status;
    use std::io;

    #[test]
    fn only_wsl_without_the_setting_is_a_notice() {
        assert!(finding(false, Ok(false)).is_none());
        assert!(finding(true, Ok(true)).is_none());
        let absent = finding(true, Ok(false)).unwrap();
        assert_eq!(absent.status, Status::Notice);
        assert_eq!(absent.check, Some(ALLOW_OTHER));
        assert!(absent.message.unwrap().contains("user_allow_other"));
        let unreadable = finding(true, Err(io::Error::other("denied"))).unwrap();
        assert_eq!(unreadable.status, Status::Notice);
    }
}
