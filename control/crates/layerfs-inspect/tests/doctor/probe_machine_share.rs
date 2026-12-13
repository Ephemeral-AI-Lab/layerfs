//! `machine.allow_other` (#1207): a notice on WSL when `/etc/fuse.conf`
//! does not allow `allow_other`, nothing otherwise.
use layerfs_inspect::doctor::probe::machine::share::{finding, ADD_USER_ALLOW_OTHER, ALLOW_OTHER};
use layerfs_inspect::doctor::verdict::Status;
use std::io;

#[test]
fn only_wsl_without_the_setting_is_a_notice() {
    assert!(finding(false, Ok(false)).is_none());
    assert!(finding(true, Ok(true)).is_none());
    let absent = finding(true, Ok(false)).unwrap();
    assert_eq!(absent.status, Status::Notice);
    assert_eq!(absent.check, Some(ALLOW_OTHER));
    assert!(absent.message.unwrap().contains(ADD_USER_ALLOW_OTHER));
    let unreadable = finding(true, Err(io::Error::other("denied"))).unwrap();
    assert_eq!(unreadable.status, Status::Notice);
}

/// The notice gives the same commands as the daemon's refusal (#1227).
#[cfg(target_os = "linux")]
#[test]
fn the_notice_gives_the_daemons_commands() {
    assert_eq!(
        ADD_USER_ALLOW_OTHER,
        layerfs_os::share::ADD_USER_ALLOW_OTHER
    );
}
