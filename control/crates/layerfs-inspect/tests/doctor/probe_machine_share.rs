//! `machine.allow_other` (#1207): a notice on WSL when `/etc/fuse.conf`
//! does not allow `allow_other`, nothing otherwise.
use layerfs_inspect::doctor::probe::machine::share::{finding, ALLOW_OTHER};
use layerfs_inspect::doctor::verdict::Status;
use layerfs_os::share::ADD_USER_ALLOW_OTHER;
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
    // The commands read the file as the caller, so on a file the caller
    // cannot read they are not offered (#1227 review).
    let message = unreadable.message.unwrap();
    assert!(!message.contains(ADD_USER_ALLOW_OTHER), "{message}");
    assert!(message.contains("make it readable"), "{message}");
}
