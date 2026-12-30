//! #1659: a call's hold on the service's Workspace-call capacity is given
//! back when its Workspace closes or drops. A panic between a successful
//! bind and the close must not keep the admission, or the capacity fills and
//! every later write of the service is refused.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::support;
use layerfs_history::WorkspaceId;
use layerfs_store_service::lookup;
use layerfs_telemetry::timer::Timing;
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use support::Fixture;

fn fixture(label: &str) -> Fixture {
    Fixture::new(label, |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    })
}

/// A successful bind admits one Workspace; closing it and dropping the
/// handle gives the admission back.
#[test]
fn a_bind_gives_its_admission_back_when_the_workspace_drops() {
    let fixture = fixture("admission-capacity-release");
    fixture.fork("work");
    let stack = lookup::project(&fixture.service.store, "installed").expect("project");
    let branch = lookup::branch(&fixture.service.store, &stack, "work").expect("branch");
    assert_eq!(fixture.service.bound(), 0);

    let bound = Timing::disabled("bind", |timing| {
        fixture.service.bind(
            WorkspaceId::from_authority([31; 32]).expect("workspace"),
            branch.id,
            timing,
        )
    })
    .0
    .expect("bind");
    assert_eq!(fixture.service.bound(), 1, "the bind admits one Workspace");

    fixture.service.release(&bound).expect("release");
    drop(bound);
    assert_eq!(
        fixture.service.bound(),
        0,
        "the admission is given back when the Workspace drops"
    );
    fixture.cleanup();
}

/// #1659: a panic in the call body, after a successful bind and before the
/// close, must not keep the admission. Before the fix the count stayed at
/// one and, once the capacity filled, every later write was refused.
#[test]
fn a_panicking_call_gives_its_admission_back() {
    let fixture = fixture("admission-capacity-panic");
    fixture.fork("work");
    let stack = lookup::project(&fixture.service.store, "installed").expect("project");
    let branch = lookup::branch(&fixture.service.store, &stack, "work").expect("branch");
    assert_eq!(fixture.service.bound(), 0);

    let bound = Timing::disabled("bind", |timing| {
        fixture.service.bind(
            WorkspaceId::from_authority([32; 32]).expect("workspace"),
            branch.id,
            timing,
        )
    })
    .0
    .expect("bind");
    assert_eq!(fixture.service.bound(), 1);

    let panicked = catch_unwind(AssertUnwindSafe(|| {
        panic!("the call body panicked after its bind");
    }));
    assert!(panicked.is_err(), "the call body panicked");
    drop(bound);
    assert_eq!(
        fixture.service.bound(),
        0,
        "a panicked call gives its admission back (#1659)"
    );
    fixture.cleanup();
}

/// A refused bind keeps no admission: the count is unchanged whether the
/// bind refused before reading or the name was unknown.
#[test]
fn a_refused_bind_keeps_no_admission() {
    let fixture = fixture("admission-capacity-refused");
    fixture.fork("work");
    assert_eq!(fixture.service.bound(), 0);

    let refused = Timing::disabled("bind", |timing| {
        fixture.service.bind_named(
            WorkspaceId::from_authority([33; 32]).expect("workspace"),
            "installed",
            "no-such-branch",
            timing,
        )
    });
    assert!(refused.0.is_err(), "the unknown Branch refuses the bind");
    assert_eq!(fixture.service.bound(), 0, "a refused bind admits nothing");
    fixture.cleanup();
}

#[test]
fn panicking_streams_do_not_exhaust_private_namespaces() {
    use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
    use layerfs_store_service::filesystem::change::run::{
        commit, Change, Changes, Source, WriteOptions,
    };

    struct Broken;
    impl Source for Broken {
        fn next(&mut self) -> Result<Option<SdkValue>, SdkRefusal> {
            panic!("stream interrupted")
        }
        fn piece(&mut self) -> Result<Option<&[u8]>, SdkRefusal> {
            unreachable!()
        }
    }
    let options = || WriteOptions {
        attempt: None,
        message: Some("write"),
        caller: None,
        expected: None,
        create: false,
        unchanged_since: None,
        show_changes: false,
        parent_floor: None,
        create_parents: false,
    };
    let fixture = fixture("admission-stream-panic");
    fixture.fork("work");
    for _ in 0..20 {
        let panic = catch_unwind(AssertUnwindSafe(|| {
            let changes = Changes::Streamed {
                source: &mut Broken,
                parse: |_| unreachable!(),
            };
            let _ = commit(
                &fixture.service,
                "installed",
                Ok("work"),
                changes,
                options(),
            );
        }))
        .expect_err("the streamed source must be reached");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"stream interrupted"));
        assert_eq!(fixture.service.bound(), 0);
    }
    let changes = [Ok(Change::Write {
        path: "/a.txt".into(),
        bytes: b"after panic",
        mode: None,
    })];
    commit(
        &fixture.service,
        "installed",
        Ok("work"),
        Changes::Listed(&changes),
        options(),
    )
    .unwrap();
    fixture.cleanup();
}
