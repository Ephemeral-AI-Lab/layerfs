//! Resumable kernel stat/lookup decisions using the ordinary Workspace evaluator.
use crate::{
    eval::Eval, BaseFacts, BaseView, Need, Refusal, ViewStat, WorkspaceError, WorkspaceResult,
};
use layerfs_content::{filesystem::PathName, ContentError};
use layerfs_overlay::{
    Inode, InodeKind, KernelDecision, KernelDirectory, KernelMount, KernelObservation, OpenFile,
    OverlayError, OverlayResult, SourceRows,
};
use std::{fmt, sync::Arc};

#[derive(Clone, Debug)]
pub enum KernelReadOperation {
    Lookup {
        parent: u64,
        name: PathName,
    },
    /// A mount-validated serial whose lookup reference was collected.
    ReacquireLeaf {
        serial: u64,
    },
    /// Attributes only: no independent read is retained.
    Getattr {
        serial: u64,
    },
    /// The target of a READ or READLINK, with the read its bytes come from.
    Data {
        serial: u64,
    },
    Open {
        serial: u64,
        writable: bool,
    },
    Opendir {
        serial: u64,
    },
}
#[derive(Debug)]
pub enum KernelReadDecision {
    Needs(Vec<Need>),
    Value(Decided),
    /// The engine lookup owner ID from a finished leaf reacquisition.
    Reacquired(u64),
    /// A refusal and, when the refusing job read it, the directory that job
    /// read: a LOOKUP that binds no name still read its parent's row, so the
    /// failure's directory attributes are those fresh facts and cost no
    /// second visit. `None` when no job read a directory (a refusal decided
    /// before the visit, or one about the name itself).
    Refused {
        refusal: Refusal,
        directory: Option<Inode>,
    },
    Failed(WorkspaceError),
}
/// What a read decided: the inode it names and, for a LOOKUP, the directory
/// it named it in. That job read the directory's own row to resolve the name,
/// so a reply that shows the directory's attributes needs no second visit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Decided {
    pub inode: Inode,
    pub parent: Option<Inode>,
    /// The next install removes the inode (`Overlay::outgoing`).
    pub outgoing: bool,
}
pub type KernelReadOutcome = KernelObservation<KernelReadDecision>;

#[derive(Debug)]
pub struct KernelReadValue {
    pub stat: ViewStat,
    /// The directory a LOOKUP named the inode in, from the same job: a reply
    /// that carries the directory's attributes reads nothing more for them.
    pub parent: Option<ViewStat>,
    /// The next install removes the inode: the kernel asks again before the
    /// next open of a path to it (`Overlay::outgoing`).
    pub outgoing: bool,
    pub file: Option<OpenFile>,
    pub directory: Option<KernelDirectory>,
    pub original: Arc<KernelReadOutcome>,
}
#[derive(Debug)]
pub struct KernelReadFailure {
    pub reason: &'static str,
    pub original: Arc<KernelReadOutcome>,
}
impl fmt::Display for KernelReadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {:?}", self.reason, self.original)
    }
}
impl std::error::Error for KernelReadFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match (&self.original.result, &self.original.decision) {
            (Err(error), _) => Some(error),
            (_, Some(KernelReadDecision::Failed(error))) => Some(error),
            _ => None,
        }
    }
}
/// One evaluation of a kernel read over current rows, supplied facts and
/// what memory holds of the job's own base.
pub(crate) fn decide_read(
    operation: &KernelReadOperation,
    facts: &BaseFacts,
    resident: Option<&BaseView>,
    mount: KernelMount,
    rows: SourceRows<'_>,
    protected: u64,
) -> OverlayResult<KernelDecision<KernelReadDecision>> {
    let wanted = match *operation {
        KernelReadOperation::Lookup { parent, .. } => parent,
        KernelReadOperation::ReacquireLeaf { serial }
        | KernelReadOperation::Getattr { serial }
        | KernelReadOperation::Data { serial }
        | KernelReadOperation::Open { serial, .. }
        | KernelReadOperation::Opendir { serial } => serial,
    };
    if wanted != protected {
        return Err(OverlayError::Stale);
    }
    let mut eval = Eval {
        rows,
        facts,
        resident,
        named: None,
        root: mount.root_serial(),
        open_serial: None,
        kernel: None,
        needs: Vec::new(),
    };
    // The directory a refusing decision read, when it read one.
    let mut refused_directory = None;
    let decision = match decide(operation, &mut eval, &mut refused_directory) {
        Ok(Some((inode, parent))) => KernelReadDecision::Value(Decided {
            outgoing: rows.outgoing(inode.serial),
            inode,
            parent,
        }),
        Ok(None) if !eval.needs.is_empty() => KernelReadDecision::Needs(eval.needs),
        Ok(None) => KernelReadDecision::Failed(
            ContentError::InvalidRecord("empty kernel read needs").into(),
        ),
        Err(WorkspaceError::Overlay(error)) => return Err(error),
        Err(WorkspaceError::Refused(refusal)) => KernelReadDecision::Refused {
            refusal,
            directory: refused_directory,
        },
        Err(error) => KernelReadDecision::Failed(error),
    };
    Ok(match decision {
        KernelReadDecision::Needs(_) => KernelDecision::Needs(decision),
        KernelReadDecision::Value(ref decided) => KernelDecision::Finished {
            inode: Some(decided.inode.clone()),
            value: decision,
        },
        _ => KernelDecision::Finished {
            inode: None,
            value: decision,
        },
    })
}
/// One read's decision: the inode and, for a LOOKUP, the directory that named
/// it. `refused` receives the directory row a refusal read,
/// when the refused operation read one (LOOKUP of a name that binds nothing).
fn decide(
    operation: &KernelReadOperation,
    eval: &mut Eval<'_>,
    refused: &mut Option<Inode>,
) -> WorkspaceResult<Option<(Inode, Option<Inode>)>> {
    match operation {
        KernelReadOperation::ReacquireLeaf { .. } => {
            Err(ContentError::InvalidRecord("leaf lookup in ordinary read decision").into())
        }
        // The source's independent read reference permits removed metadata.
        // A serial no row or base inode has any more is stale (`held`).
        KernelReadOperation::Getattr { serial } | KernelReadOperation::Data { serial } => {
            Ok(eval.held(*serial)?.map(|inode| (inode, None)))
        }
        KernelReadOperation::Opendir { serial } => {
            Ok(eval.held_directory(*serial)?.map(|inode| (inode, None)))
        }
        // The kernel names an inode it still references. A file whose
        // last name is gone stays openable under that reference, so a
        // path open racing an unlink or replacement gets the old file.
        KernelReadOperation::Open { serial, .. } => {
            let inode = eval.held(*serial)?;
            match inode {
                Some(inode) if inode.kind == InodeKind::File => Ok(Some((inode, None))),
                Some(inode) if inode.kind == InodeKind::Directory => {
                    Err(WorkspaceError::Refused(Refusal::IsDirectory))
                }
                Some(_) => Err(WorkspaceError::Refused(Refusal::Invalid)),
                None => Ok(None),
            }
        }
        KernelReadOperation::Lookup { parent, name } => {
            let directory = eval.held_directory(*parent)?;
            let layers = eval.layers(*parent, name)?;
            let bound = eval.bound(*parent, directory.as_ref(), name, layers);
            let (Some(directory), Some(bound)) = (directory, bound) else {
                return Ok(None);
            };
            let Some(serial) = bound else {
                // The name binds nothing. This job still read the directory's
                // own row, so its fresh facts answer the failure's directory
                // attributes without a second visit.
                *refused = Some(directory);
                return Err(WorkspaceError::Refused(Refusal::Missing));
            };
            // The name resolved, so the reply also says what the directory
            // is: the same job read its row, and no second visit is needed.
            Ok(eval.target(serial)?.map(|inode| (inode, Some(directory))))
        }
    }
}
