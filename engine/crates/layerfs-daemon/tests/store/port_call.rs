//! An eligible untouched visit runs without an exclusive owner job, an
//! OPENDIR runs its exclusive job in the port's call, and a stopped mount
//! runs neither.
use crate::sdk::support::Fixture;
use layerfs_history::{BranchId, HistoryName, LayerStackId, WorkspaceId};
use layerfs_store_service::store::BindRequest;
use layerfs_vfs::{
    ports::{
        mount::{Fence, Fenced},
        wait::wait,
    },
    KernelReadOperation,
};
use std::sync::Arc;

#[test]
fn untouched_and_exclusive_requests_run_in_the_call_and_a_stopped_mount_runs_none() {
    let fixture = Fixture::new("port-call", |source| {
        std::fs::write(source.join("a"), "a\n").unwrap();
        1
    });
    fixture.fork("lane");
    let client = fixture.owner.client();
    let bound = fixture
        .service
        .store
        .bind(
            client.clone(),
            BindRequest {
                workspace: WorkspaceId::from_authority([97; 32]).unwrap(),
                branch: BranchId::named(
                    LayerStackId::from_authority([23; 16]),
                    &HistoryName::new("lane").unwrap(),
                ),
            },
        )
        .unwrap()
        .workspace;
    let bound = Arc::new(bound);
    let root = {
        let operation = bound.operation().unwrap();
        let base = operation.workspace().base().unwrap();
        base.root().root_inode().serial()
    };
    let mount = client.kernel_mount(bound.route(), root).unwrap();
    let jobs = || client.diagnostics().unwrap().jobs.iter().sum::<u64>();
    let fence = Fence::default();
    let services = layerfs_daemon::mount_request(&bound, &fence).unwrap();
    let getattr = |request| {
        services.observe_visit(
            mount,
            request,
            root,
            None,
            KernelReadOperation::Getattr { serial: root },
            Arc::default(),
        )
    };

    let opendir = |request| {
        services.observe_visit(
            mount,
            request,
            root,
            None,
            KernelReadOperation::Opendir { serial: root },
            Arc::default(),
        )
    };

    let before = jobs();
    let answer = getattr(1);
    assert_eq!(
        jobs(),
        before,
        "the untouched GETATTR used the concurrent view"
    );
    assert!(wait(answer).is_ok());
    assert_eq!(jobs(), before, "and its answer ran no exclusive job");

    let answer = opendir(2);
    assert_eq!(jobs(), before + 1, "OPENDIR ran before anything was polled");
    assert!(wait(answer).is_ok());
    assert_eq!(jobs(), before + 1, "and its answer ran none");

    fence.stop();
    let Err(refused) = wait(getattr(3)) else {
        panic!("a stopped mount answered");
    };
    assert!(refused.downcast_ref::<Fenced>().is_some(), "{refused}");
    assert_eq!(jobs(), before + 1, "a stopped mount runs no job");

    drop(services);
    bound.close().unwrap();
    drop(bound);
    fixture.cleanup();
}
