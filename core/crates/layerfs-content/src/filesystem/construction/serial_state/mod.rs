//! Private serial state over the existing caller-owned raw construction port.
mod codec;
pub(crate) mod dropped;
mod initial;
mod pass;
pub(crate) mod points;
mod roots;

pub(crate) use codec::{
    change, key, serial, LOGICAL_LENGTHS, QUALIFY_CONTEXT, QUALIFY_INODE, QUALIFY_QUEUE,
};
pub(crate) use codec::{root as rebuilt_root, ROOT as REBUILT_ROOT};
pub(crate) use codec::{BINDING_CERTIFIED, BINDING_PROVISIONAL};
pub(crate) use codec::{
    TOPOLOGY_PLACED, TOPOLOGY_QUEUE, TOPOLOGY_SCANNED, TOPOLOGY_TERRITORY, TOPOLOGY_WALKED,
};
pub(crate) use dropped::DroppedParents;
pub(crate) use initial::InitialRows;
pub(crate) use pass::RecordPass;
pub(crate) use points::SerialState;
pub(crate) use roots::RebuiltRoots;
