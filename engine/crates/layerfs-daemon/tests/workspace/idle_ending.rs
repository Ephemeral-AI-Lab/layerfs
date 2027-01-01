//! The idle ending's decision is atomic with every bind
//! (`Service::close_if_idle`). Both orders of the race, made deterministic
//! at the decision itself: a bind admitted first keeps the Service open; a
//! decision taken first refuses every later bind `Busy` at `mount:ending`
//! before any Store effect (no overlay file is made).
use crate::fixture;
use layerfs_daemon::workspace::Failure;
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::daemon::{ControlCode, Reply, Request};

fn mount(f: &fixture::Fixture, tag: u8) -> Result<Reply, Failure> {
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    f.service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .map(|success| success.reply)
}

#[test]
fn a_bind_first_keeps_the_service_open() {
    let f = fixture::Fixture::new("idle-bind-first");
    let seen = f.service.changes().count().unwrap();
    let token = match mount(&f, 131).unwrap() {
        Reply::Mounted { token, .. } => token,
        other => panic!("{other:?}"),
    };
    // the count the quiet period began with is gone, and so is emptiness
    assert!(!f.service.close_if_idle(seen));
    let now = f.service.changes().count().unwrap();
    assert!(
        !f.service.close_if_idle(now),
        "a bound Workspace keeps it open"
    );
    f.service.unmount(token).unwrap();
    // a later bind still works: nothing was marked
    assert!(matches!(mount(&f, 132).unwrap(), Reply::Mounted { .. }));
    f.cleanup();
}

#[test]
fn a_decision_first_refuses_every_later_bind_before_any_effect() {
    let f = fixture::Fixture::new("idle-decision-first");
    let seen = f.service.changes().count().unwrap();
    assert!(f.service.close_if_idle(seen));
    let before: Vec<_> = std::fs::read_dir(&f.host.directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    match mount(&f, 133) {
        Err(Failure::Kernel(kernel)) => {
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Busy, "mount:ending")
            );
        }
        other => panic!("{other:?}"),
    }
    let after: Vec<_> = std::fs::read_dir(&f.host.directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before, after, "no overlay file or other effect");
    assert_eq!(f.service.workspaces(), Some(0));
    f.cleanup();
}
