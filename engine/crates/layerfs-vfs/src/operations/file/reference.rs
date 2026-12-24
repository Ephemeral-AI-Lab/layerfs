//! One reference piece: whole cells of a file that are bytes of its own
//! committed base, recorded without bytes.
use crate::eval::{refuse, Eval};
use crate::{Refusal, Time, WorkspaceResult};
use layerfs_overlay::{Changes, Inode, InodeKind, ReferencePiece};

/// Outer None: undecided this round. The piece names the file's own committed
/// content root and a source range inside that file; another root, or a range
/// past the file's committed length, is refused. Like a write, the job carries
/// the inode's size, grown to the piece's end, and its time.
pub(crate) fn reference(
    eval: &mut Eval<'_>,
    serial: u64,
    offset: u64,
    length: u64,
    source: [u8; 32],
    source_offset: u64,
    now: Time,
) -> WorkspaceResult<Option<(Changes, Inode)>> {
    let old = match eval.inode(serial)? {
        None => return Ok(None),
        Some(None) => return refuse(Refusal::Missing),
        Some(Some(inode)) => inode,
    };
    if !eval.alive(&old) && eval.open_serial != Some(serial) {
        return refuse(Refusal::Missing);
    }
    match old.kind {
        InodeKind::Directory => return refuse(Refusal::IsDirectory),
        InodeKind::Symlink => return refuse(Refusal::Invalid),
        InodeKind::File => {}
    }
    let Some(end) = offset
        .checked_add(length)
        .filter(|end| *end <= i64::MAX as u64)
    else {
        return refuse(Refusal::TooLarge);
    };
    if length == 0 {
        return refuse(Refusal::Invalid);
    }
    let Some(content) = eval.content(serial) else {
        return Ok(None);
    };
    let Some((root, committed)) = content else {
        return refuse(Refusal::Invalid);
    };
    if root != source
        || source_offset
            .checked_add(length)
            .is_none_or(|end| end > committed)
    {
        return refuse(Refusal::Invalid);
    }
    let new = Inode {
        size: old.size.max(end),
        mtime_seconds: now.seconds,
        mtime_nanoseconds: now.nanoseconds,
        ..old
    };
    let changes = Changes {
        inodes: vec![new.clone()],
        reference: Some(ReferencePiece {
            serial,
            offset,
            length,
            source,
            source_offset,
        }),
        ..Changes::default()
    };
    Ok(Some((changes, new)))
}
