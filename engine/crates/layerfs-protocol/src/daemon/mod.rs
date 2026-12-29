//! The daemon control wire: one record family per call (hello, mount,
//! Commit, unmount, forced teardown, history, capacity), each with its codec;
//! every record is re-exported here.
mod capacity;
mod commit;
mod forced;
mod hello;
mod history;
mod mount;
mod reply;
pub(crate) mod request;
mod unmount;

pub use capacity::{
    AdmissionModel, CapacityModel, RetainedFailureModel, RetainedModel, OPERATION, RECLAIM,
};
pub use commit::{
    caller_is_valid, CommitControl, ConflictReport, MergedCommit, MAXIMUM_CALLER_BYTES,
    TEXT_FIELD_LIMIT,
};
pub use forced::{
    AbortDisposition, CommitKnowledge, DetachDisposition, ForceUnmounted, ForcedCleanup,
    ForcedFacts, ForcedOutcome,
};
pub use hello::{DaemonBuild, DaemonPhase, DaemonStatus, HelloRequest, StoreSession};
pub use mount::{
    MountPhase, MountReceipt, MountStatus, MountWork, ReadyMount, TeardownCustody, TeardownStage,
    MOUNT_DIRECTORY_LIMIT, WRITEBACK_CACHE,
};
pub use request::{checked_mount_name, checked_mount_target, MOUNT_NAME_LIMIT};
pub use request::{
    Activity, Answer, Call, CleanupObservation, ControlCode, ControlRefusal, LocalObservation,
    MountPlace, Reply, Request, WorkspaceStatus, WorkspaceToken, HISTORY_WINDOW,
};
pub use unmount::{DirtyReport, UnmountControl};

#[cfg(windows)]
mod windows_nfs;
#[cfg(windows)]
pub use windows_nfs::{
    WindowsCommit, WindowsNfsControl, WindowsNfsEndpoint, WindowsNfsReply, WindowsNfsStep,
};
