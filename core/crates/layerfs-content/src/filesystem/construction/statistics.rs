//! Logical byte accounting over canonical inode values, independent of encoding.
use super::{
    super::{
        tree::{
            inode::read::{rows_after, InodeReadWork},
            pages::format::CompactInodes,
        },
        FilesystemRootId,
    },
    serial_state::{self, SerialState},
};
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::{
    compare::{
        pages::{difference, DifferenceWork},
        tree::ChangedDirectories,
        TreeTable,
    },
    AuthenticatedObjects, ContentError, ContentResult, FileView, IndexedConstructionBacking,
    ObjectId,
};
use layerfs_telemetry::timer::Timing;

fn bytes(reader: &dyn AuthenticatedObjects, value: Option<&InodeValue>) -> ContentResult<i128> {
    let Some(value) = value.filter(|value| value.kind == InodeKind::RegularFile) else {
        return Ok(0);
    };
    let (length, _) = Timing::disabled("filesystem.logical", |timing| {
        FileView::open(reader, value.content_root, timing.child("length"))
            .map(|view| view.logical_len())
    });
    Ok(i128::from(length?) * i128::from(value.namespace_ref_count))
}

/// Counts an initial root in bounded inode-leaf windows; reads file roots, not payload streams.
pub fn logical_size(
    reader: &dyn AuthenticatedObjects,
    root: FilesystemRootId,
) -> ContentResult<u64> {
    let tree = TreeTable::open(reader, root)?;
    let mut after = None;
    let mut sum = 0i128;
    loop {
        let rows = rows_after(reader, tree.table, after, &mut InodeReadWork::default())?;
        if rows.is_empty() {
            break;
        }
        for (serial, value) in rows {
            after = Some(serial);
            sum += bytes(reader, Some(&value))?;
        }
    }
    u64::try_from(sum).map_err(|_| ContentError::InvalidRecord("logical byte overflow"))
}

/// Changed file roots one length demand carries: a bounded resident window.
pub const LENGTH_WINDOW: usize = 1024;

/// Updates known logical size by page-skipping inode differences, including
/// hardlink count changes, with file lengths from `lengths`, which answers a
/// window of at most [`LENGTH_WINDOW`] regular-file content roots in order.
///
/// The lengths of the regular files the changed rows name are asked a window
/// at a time, so a Store answers them from its catalogue in one demand instead
/// of one payload read per file.
pub fn logical_size_after_with(
    reader: &dyn AuthenticatedObjects,
    before: FilesystemRootId,
    after: FilesystemRootId,
    known: u64,
    lengths: &mut dyn FnMut(&[ObjectId]) -> ContentResult<Vec<u64>>,
) -> ContentResult<u64> {
    logical_size_and_directories(reader, before, after, known, lengths, None)
}

/// [`logical_size_after_with`], noting in `directories` every directory
/// whose listing the change rewrote, from the same difference walk (#810
/// F4): a Commit's binding hints then need no second walk over the two
/// inode tables ([`crate::compare::tree::directory_bindings`]).
pub fn logical_size_and_directories(
    reader: &dyn AuthenticatedObjects,
    before: FilesystemRootId,
    after: FilesystemRootId,
    known: u64,
    lengths: &mut dyn FnMut(&[ObjectId]) -> ContentResult<Vec<u64>>,
    mut directories: Option<&mut ChangedDirectories>,
) -> ContentResult<u64> {
    if let Some(directories) = directories.as_deref_mut() {
        *directories = ChangedDirectories::between(before, after);
    }
    if before == after {
        return Ok(known);
    }
    let left = TreeTable::open(reader, before)?;
    let right = TreeTable::open(reader, after)?;
    let mut sum = i128::from(known);
    let mut window = Window::default();
    difference::<CompactInodes>(
        reader,
        Some(left.table.root),
        Some(right.table.root),
        &mut DifferenceWork::default(),
        |serial, before, after| {
            if let Some(directories) = directories.as_mut() {
                directories.note(*serial, before, after);
            }
            for (root, weight) in file_weights(before, after) {
                window.push(root, weight);
                if window.roots.len() == LENGTH_WINDOW {
                    sum = add_bytes(sum, window.drain(lengths)?)?;
                }
            }
            Ok(())
        },
    )?;
    sum = add_bytes(sum, window.drain(lengths)?)?;
    u64::try_from(sum).map_err(|_| ContentError::InvalidRecord("logical byte overflow"))
}

/// A successful construction's logical-count input, bound to its exact roots.
/// Complete length windows live in the still-held construction scope. The
/// final partial window and the existing bounded directory hints stay local.
#[derive(Debug)]
pub struct LogicalChanges {
    bindings: Option<super::captured_bindings::BindingChanges>,
    before: FilesystemRootId,
    after: FilesystemRootId,
    directories: ChangedDirectories,
    full_windows: u64,
    partial: Window,
}

impl LogicalChanges {
    /// Transfers certified bindings after the caller checks the root pair.
    pub fn take_bindings(&mut self) -> Option<super::captured_bindings::BindingChanges> {
        self.bindings.take()
    }

    /// Whether this result measures exactly the roots chosen for publication.
    pub fn matches(&self, before: FilesystemRootId, after: FilesystemRootId) -> bool {
        (self.before, self.after) == (before, after)
    }

    /// Resolves lengths through the authoritative reader after Save completion.
    /// The caller still owns the same construction scope that wrote the windows.
    pub fn count(
        mut self,
        records: &mut dyn IndexedConstructionBacking,
        known: u64,
        lengths: &mut dyn FnMut(&[ObjectId]) -> ContentResult<Vec<u64>>,
    ) -> ContentResult<(u64, ChangedDirectories)> {
        if self.before == self.after {
            return Ok((known, self.directories));
        }
        let mut sum = i128::from(known);
        let mut window = Window::default();
        for serial in 1..=self.full_windows {
            let bytes = records
                .get(serial_state::key(serial_state::LOGICAL_LENGTHS, serial))?
                .ok_or(ContentError::InvalidRecord("logical length window missing"))?;
            window.fill(&bytes)?;
            drop(bytes);
            sum = add_bytes(sum, window.drain(lengths)?)?;
        }
        sum = add_bytes(sum, self.partial.drain(lengths)?)?;
        let counted = u64::try_from(sum).map_err(|_| logical_overflow())?;
        Ok((counted, self.directories))
    }
}

/// Provisional counts and hints observed by the very leaf merge that writes the
/// inode table. They become usable only when that update returns its root.
#[derive(Default)]
pub(super) struct LogicalTransitions {
    pub(super) bindings: super::captured_bindings::BindingTransitions,
    pub(super) certified_bindings: Option<super::captured_bindings::BindingChanges>,
    directories: ChangedDirectories,
    full_windows: u64,
    partial: Window,
}

impl LogicalTransitions {
    pub fn note(
        &mut self,
        state: &SerialState<'_>,
        serial: u64,
        before: Option<InodeValue>,
        after: Option<InodeValue>,
    ) -> ContentResult<()> {
        self.bindings.prove(state, serial, before, after)?;
        if before == after {
            return Ok(());
        }
        self.directories
            .note(serial, before.as_ref(), after.as_ref());
        for (root, weight) in file_weights(before.as_ref(), after.as_ref()) {
            self.partial.push(root, weight);
            if self.partial.roots.len() == LENGTH_WINDOW {
                let serial = self
                    .full_windows
                    .checked_add(1)
                    .ok_or(ContentError::LengthOverflow)?;
                state.apply(vec![serial_state::change(
                    serial_state::LOGICAL_LENGTHS,
                    serial,
                    None,
                    self.partial.encode(),
                )])?;
                self.full_windows = serial;
                self.partial.clear();
            }
        }
        Ok(())
    }

    pub fn finish(mut self, before: FilesystemRootId, after: FilesystemRootId) -> LogicalChanges {
        self.directories.bind_roots(before, after);
        LogicalChanges {
            bindings: self.certified_bindings,
            before,
            after,
            directories: self.directories,
            full_windows: self.full_windows,
            partial: self.partial,
        }
    }
}

/// Both count paths need one authoritative length check even if only metadata
/// changed. The two equal, opposite link counts then occupy one slot. Keep
/// both checked products for counts large enough to overflow i128 with a
/// u64 length. Changed content and hardlink deltas keep their original order.
fn file_weights(
    before: Option<&InodeValue>,
    after: Option<&InodeValue>,
) -> impl Iterator<Item = (ObjectId, i128)> {
    let file = |value: &InodeValue| {
        (value.kind == InodeKind::RegularFile)
            .then_some((value.content_root, i128::from(value.namespace_ref_count)))
    };
    let old = before.and_then(file);
    let new = after.and_then(file);
    let terms = match new {
        Some((root, count)) if new == old && count <= i128::from(i64::MAX) => {
            [Some((root, 0)), None]
        }
        _ => [new, old.map(|(root, count)| (root, -count))],
    };
    terms.into_iter().flatten()
}

fn logical_overflow() -> ContentError {
    ContentError::InvalidRecord("logical byte overflow")
}

fn add_bytes(left: i128, right: i128) -> ContentResult<i128> {
    left.checked_add(right).ok_or_else(logical_overflow)
}

const WEIGHTED_ROOT_BYTES: usize = crate::object::DIGEST_BYTES + std::mem::size_of::<i128>();
const WINDOW_BYTES: usize = LENGTH_WINDOW * WEIGHTED_ROOT_BYTES;
const _: () =
    assert!(WINDOW_BYTES + std::mem::size_of::<crate::ConstructionRecordChange>() <= 65_536);

/// Pending file roots and each one's signed link count.
#[derive(Debug, Default)]
struct Window {
    roots: Vec<ObjectId>,
    weights: Vec<i128>,
}
impl Window {
    fn push(&mut self, root: ObjectId, weight: i128) {
        self.roots.push(root);
        self.weights.push(weight);
    }
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(WINDOW_BYTES);
        for (root, weight) in self.roots.iter().zip(&self.weights) {
            bytes.extend_from_slice(root.as_bytes());
            bytes.extend_from_slice(&weight.to_be_bytes());
        }
        bytes
    }
    fn fill(&mut self, bytes: &[u8]) -> ContentResult<()> {
        if bytes.len() != WINDOW_BYTES {
            return Err(ContentError::InvalidRecord("logical length window size"));
        }
        for item in bytes.chunks_exact(WEIGHTED_ROOT_BYTES) {
            let (root, weight) = item.split_at(crate::object::DIGEST_BYTES);
            let weight =
                i128::from_be_bytes(weight.try_into().map_err(|_| ContentError::UnexpectedEof)?);
            if weight.unsigned_abs() > u128::from(u64::MAX) {
                return Err(ContentError::InvalidRecord("logical length weight"));
            }
            self.roots.push(ObjectId::from_bytes(root)?);
            self.weights.push(weight);
        }
        Ok(())
    }
    fn clear(&mut self) {
        self.roots.clear();
        self.weights.clear();
    }
    fn drain(
        &mut self,
        lengths: &mut dyn FnMut(&[ObjectId]) -> ContentResult<Vec<u64>>,
    ) -> ContentResult<i128> {
        if self.roots.is_empty() {
            return Ok(0);
        }
        let answered = lengths(&self.roots)?;
        if answered.len() != self.roots.len() {
            return Err(ContentError::InvalidRecord("file length cardinality"));
        }
        let sum = answered
            .iter()
            .zip(&self.weights)
            .try_fold(0, |sum, (length, weight)| {
                let weighted = i128::from(*length)
                    .checked_mul(*weight)
                    .ok_or_else(logical_overflow)?;
                add_bytes(sum, weighted)
            })?;
        self.clear();
        Ok(sum)
    }
}
