//! Steps the daemon-fault tests share after a kernel route retained a request:
//! a local change made through the Workspace API while that route cannot
//! serve, the `commit:kernel` refusal, and a Capture parked in its readiness.
use layerfs_content::filesystem::PathName;
use layerfs_daemon::workspace::{Failure, Service, Success};
use layerfs_protocol::daemon::{ControlCode, WorkspaceToken};
use layerfs_store_service::{OwnerClient, ServiceClass};
use layerfs_vfs::{Operation, Outcome, Time};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a thread a test started may take to answer.
const WAIT: Duration = Duration::from_secs(30);

/// The answer of a thread a test started, which has [`WAIT`] to give it.
pub fn answered<T>(what: &str, running: JoinHandle<T>) -> T {
    let deadline = Instant::now() + WAIT;
    while !running.is_finished() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
    running
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

/// Creates `name` in the root of `token`'s Workspace through its own API: a
/// local change no kernel route made. The operation is released on return.
pub fn create_local(service: &Service, token: WorkspaceToken, name: &str) {
    let operation = service.operation(token).unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9300)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let outcome = operation
        .workspace()
        .mutate(
            operation.overlay(),
            operation.ports(),
            &view,
            Operation::Create {
                parent: view.root_serial(),
                name: PathName::new(name).unwrap(),
                mode: 0o644,
            },
            Time {
                seconds: 123,
                nanoseconds: 0,
            },
        )
        .unwrap();
    let Outcome::Applied { publication, .. } = outcome else {
        panic!("mutation failed: {outcome:?}");
    };
    operation.overlay().reply_attempted(publication).unwrap();
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
}

/// The detail of the `commit:kernel` refusal a kernel route that retained a
/// request gives `result`.
pub fn commit_kernel(result: Result<Success, Failure>) -> String {
    match result {
        Err(Failure::Kernel(kernel)) => {
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Failed, "commit:kernel")
            );
            kernel.detail
        }
        other => panic!("Commit must refuse at commit:kernel: {other:?}"),
    }
}

/// Whether a Capture of `client`'s Workspace waits for a reply attempt while
/// `committing` runs. A waiting Capture counts one General job per readiness
/// check, and the observation that wakes it counts one of its own: two jobs
/// beyond the count before it, three times over, are its re-checks.
pub fn capture_parked<T>(client: &OwnerClient, committing: &JoinHandle<T>) -> bool {
    let general = || client.diagnostics().unwrap().jobs[ServiceClass::General as usize];
    (0..3).all(|_| {
        let before = general();
        client.resources().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while general() < before + 2 && Instant::now() < deadline && !committing.is_finished() {
            std::thread::sleep(Duration::from_millis(2));
        }
        general() >= before + 2
    })
}
