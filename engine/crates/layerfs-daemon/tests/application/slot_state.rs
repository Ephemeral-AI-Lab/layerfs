//! Regression coverage for flat control-connection admission (`Slots`) and
//! recovery-slot operation filtering.
use layerfs_daemon::application::internals::{
    recovery_request, SlotCounts, SlotTicket, Slots, Table,
};
use layerfs_protocol::daemon::Request;
use std::{sync::Arc, thread};

const LIMIT: usize = 32;

#[test]
fn admits_up_to_limit_and_refuses_next() {
    let mut slots = Slots::new(LIMIT);
    let mut tickets = Vec::new();
    for _ in 0..LIMIT {
        tickets.push(slots.admit().expect("within limit"));
    }
    assert_eq!(slots.admit(), None, "admitted beyond limit");
    assert_eq!(
        slots.counts(),
        SlotCounts {
            open: LIMIT,
            limit: LIMIT,
        }
    );
    assert!(slots.finish(tickets.pop().unwrap()));
    assert_eq!(
        slots.counts(),
        SlotCounts {
            open: LIMIT - 1,
            limit: LIMIT,
        }
    );
    let replacement = slots.admit().expect("slot freed");
    assert_eq!(replacement.index, LIMIT - 1);
    assert_eq!(slots.admit(), None);
}

#[test]
fn duplicate_or_out_of_range_finish_changes_nothing() {
    let mut slots = Slots::new(LIMIT);
    let ticket = slots.admit().unwrap();
    assert!(slots.finish(ticket));
    assert!(!slots.finish(ticket));
    assert!(!slots.finish(SlotTicket { index: LIMIT }));
    assert_eq!(
        slots.counts(),
        SlotCounts {
            open: 0,
            limit: LIMIT,
        }
    );
}

/// Recovery admits status, ticketed teardown, release, drain and the operator read model.
#[test]
fn recovery_request_admits_only_the_recovery_set() {
    use layerfs_history::WorkspaceId;
    use layerfs_protocol::sdk::SdkCall;
    let token = layerfs_protocol::daemon::WorkspaceToken {
        workspace: WorkspaceId::from_authority([1; 32]).unwrap(),
        namespace: 0,
    };
    assert!(recovery_request(&Request::Status(token)));
    assert!(recovery_request(&Request::ResumeRelease(token)));
    assert!(recovery_request(&Request::RevokeForUnmount(token)));
    assert!(recovery_request(&Request::DetachRevoked(token, 1)));
    assert!(recovery_request(&Request::Drain(token)));
    assert!(recovery_request(&Request::Sdk(SdkCall {
        method: layerfs_protocol::daemon::OPERATION.to_owned(),
        args: layerfs_protocol::sdk::SdkValue::Null,
    })));
    // Everything else is refused.
    assert!(!recovery_request(&Request::EndSession));
    assert!(!recovery_request(&Request::Hello(
        layerfs_protocol::daemon::HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }
    )));
    assert!(!recovery_request(&Request::Sdk(SdkCall {
        method: "sandbox.list_workspaces".to_owned(),
        args: layerfs_protocol::sdk::SdkValue::Null,
    })));
    assert!(!recovery_request(&Request::Mount {
        workspace: WorkspaceId::from_authority([2; 32]).unwrap(),
        target: layerfs_protocol::daemon::BindTarget::Named {
            project: "project".to_owned(),
            branch: "branch".to_owned()
        },
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions::default(),
    }));
    assert!(!recovery_request(&Request::Commit(
        layerfs_protocol::daemon::CommitControl {
            caller: None,
            token,
            force: false,
            message: None,
            expected: None,
        },
        None
    )));
}

#[test]
fn a_panic_in_one_holder_leaves_the_table_whole_for_the_next() {
    let table = Arc::new(Table::new(Slots::new(LIMIT)));
    let holder = {
        let table = table.clone();
        thread::spawn(move || {
            let mut slots = table.lock();
            slots.admit().unwrap();
            panic!("holder panic");
        })
    };
    assert!(holder.join().is_err());

    let mut slots = table.lock();
    assert_eq!(slots.counts().open, 1);
    let next = slots.admit().unwrap();
    assert_eq!(next.index, 1);
    assert!(slots.finish(SlotTicket { index: 0 }));
    assert!(slots.finish(next));
    assert_eq!(
        slots.counts(),
        SlotCounts {
            open: 0,
            limit: LIMIT,
        }
    );
}

#[test]
fn reserved_socket_is_separate_and_charged_until_its_worker_finishes() {
    let mut slots = Slots::new(LIMIT);
    for _ in 0..LIMIT {
        slots.admit().unwrap();
    }
    let reserved = slots.reserve().unwrap();
    assert!(slots.admit().is_none());
    assert!(slots.reserve().is_none());
    assert_eq!(slots.counts().open, LIMIT);
    assert!(slots.finish(reserved));
    assert_eq!(slots.counts().open, LIMIT);
    assert!(slots.reserve().is_some());
}
