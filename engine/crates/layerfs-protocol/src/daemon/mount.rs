//! Mount attachment records for Ready and status.
use crate::{
    daemon::history::{boolean, put_token, token},
    daemon::WorkspaceToken,
    provision::daemon_setup::KernelRoute,
    provision::daemon_setup::{put_route, route},
    provision::install::ControlError,
    wire::{Reader, Writer},
};
/// Longest mount directory a Ready or status record carries.
pub const MOUNT_DIRECTORY_LIMIT: usize = 1024;
/// Kernel connection identity and the profile actually negotiated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MountReceipt {
    /// The kernel route that made this mount. Only a FUSE route has a
    /// connection; an NFS receipt carries zero connection facts.
    pub route: KernelRoute,
    /// Engine mount incarnation, unique within its never-reused namespace.
    pub mount: u64,
    /// Engine root serial presented as kernel inode 1.
    pub root: u64,
    /// Kernel mount identifier observed in the daemon's mount table.
    pub mount_id: u64,
    /// Anonymous device major of this connection.
    pub device_major: u32,
    /// Anonymous device minor; also the connection's control identifier.
    pub device_minor: u32,
    /// Negotiated kernel protocol major.
    pub abi_major: u32,
    /// Negotiated kernel protocol minor.
    pub abi_minor: u32,
    /// Capability bits the kernel offered.
    pub offered: u64,
    /// Capability bits selected; offered bits are never reported as selected.
    pub selected: u64,
    /// Negotiated largest write.
    pub max_write: u32,
    /// Negotiated readahead window.
    pub max_readahead: u32,
    /// Negotiated background request limit.
    pub max_background: u16,
    /// Negotiated congestion threshold.
    pub congestion_threshold: u16,
    /// Kernel page size at negotiation.
    pub page_size: u32,
    /// Receive loops that entered service on the shared descriptor.
    pub loops: u16,
    /// A connection-specific abort control was bound for later forced teardown.
    pub abort_bound: bool,
}
/// The `FUSE_WRITEBACK_CACHE` capability bit (`1 << 16`) of
/// [`MountReceipt::selected`]: set exactly on a mount attached with
/// `writeback: true`.
pub const WRITEBACK_CACHE: u64 = 1 << 16;
impl MountReceipt {
    /// The mount negotiated the kernel writeback cache.
    pub const fn writeback(&self) -> bool {
        self.selected & WRITEBACK_CACHE != 0
    }
    /// The kernel side of this mount can hold a write a program has finished:
    /// the writeback cache, or an NFS client.
    /// [`Request::Drain`](super::Request::Drain) brings such writes in.
    pub fn holds_writes(&self) -> bool {
        self.writeback() || self.route == KernelRoute::Nfs
    }
}
/// Original Ready acknowledgement: where the Workspace is mounted and how.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadyMount {
    /// Exact attached incarnation and namespace.
    pub token: WorkspaceToken,
    /// Absolute mount directory inside the daemon's mount namespace.
    pub directory: String,
    /// Kernel identity and negotiation facts.
    pub receipt: MountReceipt,
}
/// Maintained mount request and loop counters; no scan and no syscall.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MountWork {
    /// Receive loops configured for this connection.
    pub loops_configured: u16,
    /// Loops that entered service.
    pub loops_entered: u16,
    /// Loops that have exited.
    pub loops_exited: u16,
    /// Loops known joined.
    pub loops_joined: u16,
    /// Requests executing on this mount's plain workers.
    pub active: u32,
    /// Requests that reached a disposition.
    pub completed: u64,
    /// Kernel frames served on this mount's receive workers.
    pub served: u64,
    /// Kernel frames answered inline with no engine or Store work.
    pub inline: u64,
    /// Kernel frames refused by declared policy.
    pub refused: u64,
    /// Kernel frames answered with a terminal error after receive stopped.
    pub terminal: u64,
    /// Bounded lookup-decrement ownership units, distinct from frames.
    pub forget_units: u64,
}
/// Bounded mount block of a status observation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountStatus {
    /// The kernel mount is attached, its handshake complete and every
    /// receive loop serving. False while unattached, while one Attach is in
    /// flight and once a terminal unmount owns the mount; `ready` and
    /// `detached` tell those apart.
    pub mounted: bool,
    /// Original Ready receipt while a connection is owned.
    pub ready: Option<ReadyMount>,
    /// Kernel detach is known for the owned connection.
    pub detached: bool,
    /// Maintained counters while a connection is owned.
    pub work: Option<MountWork>,
}
fn put_receipt(out: &mut Writer, value: &MountReceipt) -> Result<(), ControlError> {
    put_route(out, value.route)?;
    out.put(&value.mount.to_be_bytes())?;
    out.put(&value.root.to_be_bytes())?;
    out.put(&value.mount_id.to_be_bytes())?;
    for field in [
        value.device_major,
        value.device_minor,
        value.abi_major,
        value.abi_minor,
    ] {
        out.put(&field.to_be_bytes())?;
    }
    out.put(&value.offered.to_be_bytes())?;
    out.put(&value.selected.to_be_bytes())?;
    out.put(&value.max_write.to_be_bytes())?;
    out.put(&value.max_readahead.to_be_bytes())?;
    out.put(&value.max_background.to_be_bytes())?;
    out.put(&value.congestion_threshold.to_be_bytes())?;
    out.put(&value.page_size.to_be_bytes())?;
    out.put(&value.loops.to_be_bytes())?;
    out.byte(u8::from(value.abort_bound))
}
fn receipt(input: &mut Reader<'_>) -> Result<MountReceipt, ControlError> {
    Ok(MountReceipt {
        route: route(input)?,
        mount: u64::from_be_bytes(input.array()?),
        root: u64::from_be_bytes(input.array()?),
        mount_id: u64::from_be_bytes(input.array()?),
        device_major: u32::from_be_bytes(input.array()?),
        device_minor: u32::from_be_bytes(input.array()?),
        abi_major: u32::from_be_bytes(input.array()?),
        abi_minor: u32::from_be_bytes(input.array()?),
        offered: u64::from_be_bytes(input.array()?),
        selected: u64::from_be_bytes(input.array()?),
        max_write: u32::from_be_bytes(input.array()?),
        max_readahead: u32::from_be_bytes(input.array()?),
        max_background: u16::from_be_bytes(input.array()?),
        congestion_threshold: u16::from_be_bytes(input.array()?),
        page_size: u32::from_be_bytes(input.array()?),
        loops: u16::from_be_bytes(input.array()?),
        abort_bound: boolean(input)?,
    })
}
pub(crate) fn put_ready(out: &mut Writer, value: &ReadyMount) -> Result<(), ControlError> {
    if value.directory.is_empty()
        || value.directory.len() > MOUNT_DIRECTORY_LIMIT
        || value.receipt.mount == 0
        || value.receipt.root == 0
    {
        return Err(ControlError("mount Ready fields"));
    }
    put_token(out, value.token)?;
    out.blob(value.directory.as_bytes())?;
    put_receipt(out, &value.receipt)
}
pub(crate) fn ready(input: &mut Reader<'_>) -> Result<ReadyMount, ControlError> {
    let value = ReadyMount {
        token: token(input)?,
        directory: input.text(MOUNT_DIRECTORY_LIMIT)?,
        receipt: receipt(input)?,
    };
    if value.directory.is_empty() || value.receipt.mount == 0 || value.receipt.root == 0 {
        return Err(ControlError("mount Ready fields"));
    }
    Ok(value)
}
pub(crate) fn put_work(out: &mut Writer, value: &MountWork) -> Result<(), ControlError> {
    for field in [
        value.loops_configured,
        value.loops_entered,
        value.loops_exited,
        value.loops_joined,
    ] {
        out.put(&field.to_be_bytes())?;
    }
    out.put(&value.active.to_be_bytes())?;
    for field in [
        value.completed,
        value.served,
        value.inline,
        value.refused,
        value.terminal,
        value.forget_units,
    ] {
        out.put(&field.to_be_bytes())?;
    }
    Ok(())
}
pub(crate) fn work(input: &mut Reader<'_>) -> Result<MountWork, ControlError> {
    Ok(MountWork {
        loops_configured: u16::from_be_bytes(input.array()?),
        loops_entered: u16::from_be_bytes(input.array()?),
        loops_exited: u16::from_be_bytes(input.array()?),
        loops_joined: u16::from_be_bytes(input.array()?),
        active: u32::from_be_bytes(input.array()?),
        completed: u64::from_be_bytes(input.array()?),
        served: u64::from_be_bytes(input.array()?),
        inline: u64::from_be_bytes(input.array()?),
        refused: u64::from_be_bytes(input.array()?),
        terminal: u64::from_be_bytes(input.array()?),
        forget_units: u64::from_be_bytes(input.array()?),
    })
}
fn put_optional_work(out: &mut Writer, value: &Option<MountWork>) -> Result<(), ControlError> {
    out.byte(u8::from(value.is_some()))?;
    match value {
        Some(value) => put_work(out, value),
        None => Ok(()),
    }
}
fn optional_work(input: &mut Reader<'_>) -> Result<Option<MountWork>, ControlError> {
    if boolean(input)? {
        Ok(Some(work(input)?))
    } else {
        Ok(None)
    }
}
pub(crate) fn put_mount(out: &mut Writer, value: &MountStatus) -> Result<(), ControlError> {
    out.byte(u8::from(value.mounted))?;
    out.byte(u8::from(value.ready.is_some()))?;
    if let Some(ready) = &value.ready {
        put_ready(out, ready)?;
    }
    out.byte(u8::from(value.detached))?;
    put_optional_work(out, &value.work)
}
pub(crate) fn mount(input: &mut Reader<'_>) -> Result<MountStatus, ControlError> {
    let mounted = boolean(input)?;
    let ready = if boolean(input)? {
        Some(ready(input)?)
    } else {
        None
    };
    Ok(MountStatus {
        mounted,
        ready,
        detached: boolean(input)?,
        work: optional_work(input)?,
    })
}
