//! The diagnostic endpoint reads registry facts without Store SQL or overlay jobs.
#[path = "../../../layerfs-store-service/tests/support/installed_store.rs"]
#[allow(dead_code)]
mod installed;
#[path = "../../../layerfs-store-service/tests/support/sdk.rs"]
#[allow(dead_code)]
mod support;
use layerfs_daemon::{workspace::Service, ServiceClass};
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{Reply, Request};
use layerfs_protocol::sdk::{SdkCall, SdkValue};

fn page(service: &Service, offset: i64, generation: Option<String>) -> Reply {
    service
        .execute_control(&Request::Sdk(SdkCall {
            method: "sandbox.doctor_workspaces".into(),
            args: SdkValue::map([
                ("offset", SdkValue::Int(offset)),
                (
                    "generation",
                    generation.map_or(SdkValue::Null, SdkValue::text),
                ),
            ]),
        }))
        .unwrap()
        .reply
}
#[test]
fn registry_observation_is_complete_read_only_and_detects_membership_changes() {
    let fixture = support::Fixture::new("doctor-registry", |_| 0);
    let service = Service::new(fixture.service.store.clone(), &fixture.owner);
    let before = fixture.work();
    let Reply::Sdk(empty) = page(&service, 0, None) else {
        panic!("empty registry")
    };
    assert_eq!(empty.get_int("total"), Some(0));
    assert_eq!(empty.get("next_offset"), Some(&SdkValue::Null));
    let after = fixture.work();
    assert_eq!(
        (before.statements, before.object_batches),
        (after.statements, after.object_batches)
    );
    let bound = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([7; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(fixture.host.branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap();
    let Reply::Mounted { token, .. } = bound.reply else {
        panic!("bind")
    };
    let generation = empty.get_text("generation").unwrap().to_owned();
    let Reply::SdkRefused(changed) = page(&service, 0, Some(generation)) else {
        panic!("changed membership")
    };
    assert_eq!(changed.code, "Changed");
    let before = fixture.work();
    let Reply::Sdk(one) = page(&service, 0, None) else {
        panic!("registry")
    };
    assert_eq!(one.get_int("total"), Some(1));
    let Some(SdkValue::List(rows)) = one.get("workspaces") else {
        panic!("rows")
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get_text("activity"), Some("idle"));
    assert!(!rows[0].get_bool("mounted"));
    let after = fixture.work();
    assert_eq!(
        (before.statements, before.object_batches),
        (after.statements, after.object_batches)
    );
    // One Workspace's parked owner job holds nothing another Mount or the
    // registry read waits for (#469: no mount admission reads another
    // Workspace's state). The holder runs one owner job on the bound
    // Workspace and parks inside it, under its connection lock; a second
    // Mount then completes, and every registry read meanwhile is a complete
    // page that shows it. GUARD only turns a broken construction into a
    // failure instead of a hang: the holder lets itself go at GUARD.
    const GUARD: std::time::Duration = std::time::Duration::from_secs(30);
    use std::sync::mpsc;
    let (route, overlay) = {
        let operation = service.operation(token).unwrap();
        (operation.workspace().route(), operation.overlay().clone())
    };
    let second = WorkspaceId::from_authority([8; 32]).unwrap();
    let branch = fixture.host.branch;
    let (entered, parked) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let (expired, expiry) = mpsc::channel::<()>();
    let second_token = std::thread::scope(|scope| {
        let release = release;
        let expired = expired;
        let holder = scope.spawn(move || {
            overlay.call(route, ServiceClass::General, None, move |_| {
                let _ = entered.send(());
                match released.recv_timeout(GUARD) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let _ = expired.send(());
                    }
                }
                Ok(())
            })
        });
        parked
            .recv_timeout(GUARD)
            .expect("owner job entered the Workspace connection lock");
        let bound = service
            .execute_control(&Request::Mount {
                workspace: second,
                target: layerfs_protocol::daemon::BindTarget::Id(branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap();
        let Reply::Mounted { token, .. } = bound.reply else {
            panic!("second bind")
        };
        let before_page = fixture.work();
        let Reply::Sdk(held) = page(&service, 0, None) else {
            panic!("a registry read waited for another Workspace's owner job")
        };
        assert_eq!(held.get_int("total"), Some(2));
        let after_page = fixture.work();
        assert_eq!(
            (before_page.statements, before_page.object_batches),
            (after_page.statements, after_page.object_batches)
        );
        assert!(
            expiry.try_recv().is_err(),
            "the holder released itself: the Mount waited for its owner job"
        );
        release.send(()).expect("holder still parked");
        holder.join().unwrap().expect("parked owner job");
        token
    });
    service.unmount(second_token).unwrap();
    let Reply::Sdk(released) = page(&service, 0, None) else {
        panic!("registry read")
    };
    assert_eq!(released, one);
    service.unmount(token).unwrap();
    drop(service);
    fixture.cleanup();
}
