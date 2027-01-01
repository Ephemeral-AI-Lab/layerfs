//! What a mount's answer says of its Store's daemon in the Sandbox: whether
//! one runs, which the Sandbox's entry of the daemon records (D6). Since
//! layerfs-project#542 it says nothing of the login the daemon dials.
use layerfs_home::disk::with_field;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_workspace::route::send::daemon_after;

fn with(code: &str, marks: &[&str]) -> SdkRefusal {
    let refusal = refused(code, "refused");
    let detail = (marks.iter()).fold(refusal.detail, |detail, mark| {
        with_field(detail, mark, SdkValue::Bool(true))
    });
    SdkRefusal { detail, ..refusal }
}

#[test]
fn a_mount_answer_says_whether_its_daemon_runs() {
    let runs = Some(true);
    assert_eq!(daemon_after(&Ok(SdkValue::Null)), runs);
    for (code, marks, expected) in [
        // refused by the daemon the mount was placed on, or for its capacity
        ("NoSuchBranch", vec!["daemon"], runs),
        // it could not be ended: its process was not read
        ("Busy", vec!["daemon"], runs),
        // it gave no answer; the server is not reached
        ("Busy", vec!["daemon", "unanswered"], runs),
        ("Unavailable", vec!["daemon"], runs),
        // refused before any daemon, and an outcome not known
        ("NoSuchSandbox", vec![], Some(false)),
        // the retired `placed` mark of an earlier build says nothing
        ("NoSuchSandbox", vec!["placed"], Some(false)),
        ("Unknown", vec![], None),
    ] {
        let refusal = with(code, &marks);
        assert_eq!(daemon_after(&Err(refusal)), expected, "{code} {marks:?}");
    }
}
