//! What a mount's answer says of its Store's daemon in the Sandbox
//! (Ephemeral-AI-Lab/layerfs#1277): the Sandbox's entry of the daemon takes
//! the address and login the mount carried only from a mount that was placed
//! on it. A refusal that left a daemon as it was says that one runs and no
//! more, or `sandbox doctor` would stop warning of a daemon that still dials
//! the earlier login.
// Exercises the Unix cross-login placement route.
#![cfg(unix)]
use layerfs_home::disk::with_field;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::route::place::{OTHER_LOGIN, PLACED};
use layerfs_workspace::route::send::daemon_after;

fn with(code: &str, marks: &[&str]) -> SdkRefusal {
    let refusal = refused(code, "refused");
    let detail = (marks.iter()).fold(refusal.detail, |detail, mark| {
        with_field(detail, mark, SdkValue::Bool(true))
    });
    SdkRefusal { detail, ..refusal }
}

#[test]
fn only_a_mount_that_was_placed_says_what_the_daemon_dials() {
    let runs = Some(true);
    assert_eq!(daemon_after(&Ok(SdkValue::Null)), (runs, true));
    for (code, marks, expected) in [
        // refused by the daemon the mount was placed on, or for its capacity
        ("NoSuchBranch", vec!["daemon", PLACED], (runs, true)),
        // it could not be ended: its process was not read
        ("Busy", vec!["daemon"], (runs, false)),
        // it gave no answer; it dials another login; the server is not reached
        ("Busy", vec!["daemon", "unanswered"], (runs, false)),
        ("Unavailable", vec!["daemon", OTHER_LOGIN], (runs, false)),
        ("Unavailable", vec!["daemon"], (runs, false)),
        // refused before any daemon, and an outcome not known
        ("NoSuchSandbox", vec![], (Some(false), false)),
        ("Unknown", vec![], (None, false)),
    ] {
        let refusal = with(code, &marks);
        assert_eq!(daemon_after(&Err(refusal)), expected, "{code} {marks:?}");
    }
}
