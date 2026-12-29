//! The daemon control wire: one record family per call (hello, mount,
//! Commit, unmount, forced teardown, history, capacity), each with its codec;
//! every record is re-exported here.
/// A revoked generation for which no detach has yet been admitted.
/// Valid only on Status for the same daemon and token with activity Closing.
pub const REVOKED_BEFORE_DETACH: &str = "Workspace revoked before detach";
/// Kernel teardown and reader close finished, but the Store refused the intent release.
pub const RELEASE_PENDING: &str = "Workspace revoked; Store release refused";
/// The daemon retained the mount after a definite refusal. Only detach may repeat.
pub const DETACH_RETRYABLE: &str = "Workspace revoked; detach refused and retryable";

mod capacity;
mod commit;
mod forced;
mod hello;
mod history;
mod mount;
mod reply;
pub(crate) mod request;

pub use capacity::{CapacityModel, OPERATION};
pub use commit::{
    caller_is_valid, CommitControl, ConflictReport, MergedCommit, MAXIMUM_CALLER_BYTES,
    TEXT_FIELD_LIMIT,
};
pub use forced::{
    AbortDisposition, CommitKnowledge, DetachDisposition, ForceUnmounted, ForcedCleanup,
    ForcedFacts, ForcedOutcome,
};
pub use hello::{
    version_refusal, DaemonBuild, DaemonPhase, DaemonStatus, HelloRequest, StoreSession,
};
pub use mount::{
    MountPhase, MountReceipt, MountStatus, MountWork, ReadyMount, TeardownCustody, TeardownStage,
    MOUNT_DIRECTORY_LIMIT, WRITEBACK_CACHE,
};
pub use request::{checked_mount_name, checked_mount_target, MOUNT_NAME_LIMIT};
pub use request::{
    Activity, Answer, Call, ControlCode, ControlRefusal, LocalObservation, MountPlace, Reply,
    Request, WorkspaceStatus, WorkspaceToken,
};

#[cfg(windows)]
mod windows_nfs;
#[cfg(windows)]
pub use windows_nfs::{
    WindowsCommit, WindowsNfsControl, WindowsNfsEndpoint, WindowsNfsReply, WindowsNfsStep,
};
