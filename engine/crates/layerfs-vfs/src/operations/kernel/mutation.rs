//! The original result of one kernel mutation and the kernel custody that
//! its own reply hands over.
use crate::{JobOutcome, Operation, ViewStat, WorkspaceResult};
use layerfs_overlay::{KernelEffect, OpenFile};

/// The original owner result. A descriptor is present only for an applied
/// create-and-open; it is usable only when `result` is the applied outcome.
#[derive(Debug)]
pub struct KernelMutationOutcome {
    pub result: WorkspaceResult<JobOutcome>,
    pub file: Option<OpenFile>,
    pub wcc: [(Option<ViewStat>, Option<ViewStat>); 2],
    pub detached: Option<ViewStat>,
    /// The inode a RENAME moved. Its row is unchanged by the move, so these
    /// are the facts the deciding visit read.
    pub moved: Option<ViewStat>,
}
/// The kernel custody an applied reply creates. Every entry-bearing
/// operation takes exactly one lookup reference on the bound inode.
pub(crate) fn effect(
    operation: &Operation,
    fresh: Option<u64>,
    open: Option<bool>,
) -> KernelEffect {
    let entry = |serial, parent, directory| KernelEffect::Entry {
        serial,
        parent,
        directory,
    };
    match (operation, fresh) {
        #[cfg(windows)]
        (
            Operation::WindowsCreate {
                parent, directory, ..
            },
            Some(serial),
        ) => match open {
            Some(writable) => KernelEffect::Open {
                serial,
                parent: *parent,
                writable,
            },
            None => entry(serial, *parent, *directory),
        },
        (Operation::Create { parent, .. }, Some(serial)) => match open {
            Some(writable) => KernelEffect::Open {
                serial,
                parent: *parent,
                writable,
            },
            None => entry(serial, *parent, false),
        },
        (Operation::Mkdir { parent, .. }, Some(serial)) => entry(serial, *parent, true),
        (Operation::Symlink { parent, .. }, Some(serial)) => entry(serial, *parent, false),
        #[cfg(windows)]
        (Operation::ReplacePlaceholder { parent, .. }, Some(serial)) => {
            entry(serial, *parent, false)
        }
        (Operation::Link { serial, parent, .. }, _) => entry(*serial, *parent, false),
        _ => KernelEffect::None,
    }
}
