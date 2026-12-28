//! Indexed FIFO and namespace-depth frames with guarded cursor acknowledgement.
use super::reduce::{IndexedReducer, PASS_ROWS, RELEASE_ROWS};
use super::{rows::RowCursor, wire};
use crate::filesystem::construction::reference_count::release::ReleaseWork;
use crate::filesystem::construction::serial_state::REBUILT_ROOT;
use crate::filesystem::objects::FilesystemObjects;
use crate::filesystem::tree::directory::read::{list_after, DirectoryReadWork};
use crate::filesystem::tree::inode::read::{lookup_many, InodeReadWork, InodeTable};
use crate::filesystem::tree::pages::finish::{empty_directory_root, DirectoryRoot};
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::{ConstructionRecordChange, ContentError, ContentResult, ObjectId};

/// Zero rows one seed job queues: a work item and a node each, inside the 64
/// changes of one guarded job.
const QUEUE_ROWS: usize = 32;
/// Most seed rows sharing one base-inode lookup. Each level needs at most one
/// page per serial, so at most 256 canonical pages are read at a time.
const SEED_READ_ROWS: usize = 256;

struct Frontier {
    tail: u64,
    head: u64,
    depth: u64,
    /// The root of a directory without names, which has nothing to walk.
    empty: ObjectId,
    work: ReleaseWork,
}

pub(crate) fn release(
    objects: &FilesystemObjects<'_>,
    table: InodeTable,
    reducer: &mut IndexedReducer<'_, '_>,
    root: u64,
) -> ContentResult<(ReleaseWork, u64)> {
    // The seed pass reads stored rows: every held effect is written first.
    reducer.flush()?;
    if !reducer.lowered {
        return Ok((ReleaseWork::default(), 0));
    }
    let mut frontier = Frontier {
        tail: 0,
        head: 0,
        depth: 0,
        empty: empty_directory_root()?.0,
        work: ReleaseWork::default(),
    };
    let reads = seed(objects, table, reducer, root, &mut frontier)?;
    // Membership was sealed for the complete seed pass. New rows, including
    // lower serials, are now allowed; the later final pass starts from None.
    loop {
        let keys = reducer.state.keys_after(wire::WORK, None)?;
        let ordinals = keys
            .into_iter()
            .map(wire::serial)
            .collect::<ContentResult<Vec<_>>>()?;
        if !ordinals.is_empty() {
            for ordinals in ordinals.chunks(RELEASE_ROWS) {
                frontier.transfer(objects, reducer, ordinals)?;
            }
            continue;
        }
        if frontier.head != frontier.tail {
            return Err(ContentError::InvalidRecord(
                "filesystem release work missing",
            ));
        }
        if frontier.depth == 0 {
            break;
        }
        frontier.page(objects, table, reducer)?;
    }
    Ok((frontier.work, reads))
}

/// Queues every directory the operation left without a name. A file or a
/// symlink holds no names: its count alone takes it out of the result.
fn seed(
    objects: &FilesystemObjects<'_>,
    table: InodeTable,
    reducer: &mut IndexedReducer<'_, '_>,
    root: u64,
    frontier: &mut Frontier,
) -> ContentResult<u64> {
    let mut cursor = RowCursor::new(reducer);
    let mut reads = 0u64;
    loop {
        let rows = cursor.window(reducer, SEED_READ_ROWS)?;
        if rows.is_empty() {
            break;
        }
        reducer.work.serials_scanned = reducer
            .work
            .serials_scanned
            .saturating_add(rows.len() as u64);
        // Only an inode that lost more bindings than it gained can be left
        // without one: no other needs its base's count here.
        let lowered = rows
            .into_iter()
            .filter(|(_, tally)| tally.lost > tally.gained)
            .collect::<Vec<_>>();
        let serials = lowered
            .iter()
            .map(|(serial, _)| *serial)
            .collect::<Vec<_>>();
        let bases = lookup_many(
            objects.base_reader(),
            table,
            &serials,
            &mut InodeReadWork::default(),
        )?;
        reads = reads.saturating_add(serials.len() as u64);
        let mut ended = Vec::with_capacity(lowered.len());
        for ((serial, tally), base) in lowered.into_iter().zip(bases) {
            let base = base.ok_or(ContentError::InvalidRecord("effect inode record"))?;
            if tally.count(base.namespace_ref_count)? == 0 && serial != root {
                ended.push((serial, base));
            }
        }
        let mut queued = Vec::new();
        let mut tail = frontier.tail;
        for (serial, base) in directories(reducer, ended)? {
            if queued.len() == 2 * QUEUE_ROWS {
                frontier.queue(reducer, &mut queued, tail)?;
            }
            tail = tail.checked_add(1).ok_or(ContentError::LengthOverflow)?;
            let item = wire::Item {
                serial,
                base: Some(base),
            };
            queued.push(wire::change(wire::WORK, tail, None, Some(item.encode())));
            queued.push(wire::change(wire::NODE, serial, None, Some(vec![1, 0])));
        }
        frontier.queue(reducer, &mut queued, tail)?;
    }
    Ok(reads)
}

/// Those of the inodes without a name that end as directories: a supplied
/// value decides over the base's.
fn directories(
    reducer: &IndexedReducer<'_, '_>,
    mut ended: Vec<(u64, InodeValue)>,
) -> ContentResult<Vec<(u64, InodeValue)>> {
    let serials = ended.iter().map(|(serial, _)| *serial).collect::<Vec<_>>();
    let mut supplied = Vec::with_capacity(serials.len());
    for serials in serials.chunks(PASS_ROWS) {
        supplied.extend(reducer.input.values_for(serials)?);
    }
    if supplied.len() != ended.len() {
        return Err(ContentError::InvalidRecord("released inode values"));
    }
    let mut supplied = supplied.into_iter();
    ended.retain(|(_, base)| {
        supplied.next().flatten().unwrap_or(*base).kind == InodeKind::Directory
    });
    Ok(ended)
}

impl Frontier {
    /// Publishes the queued work items and nodes of the seed as one job.
    fn queue(
        &mut self,
        reducer: &IndexedReducer<'_, '_>,
        queued: &mut Vec<ConstructionRecordChange>,
        tail: u64,
    ) -> ContentResult<()> {
        if queued.is_empty() {
            return Ok(());
        }
        let mut changes = std::mem::take(queued);
        changes.sort_by_key(|change| change.key);
        reducer.state.apply(changes)?;
        self.tail = tail;
        Ok(())
    }
    /// Moves at most [`RELEASE_ROWS`] queued items, in FIFO order, to the
    /// released state: their work records are one read job, their nodes and
    /// rebuilt roots a second, and every deletion, node step and new frame one
    /// guarded job. The first refusal in item order is the one returned, and a
    /// refusal applies nothing of the job.
    fn transfer(
        &mut self,
        objects: &FilesystemObjects<'_>,
        reducer: &mut IndexedReducer<'_, '_>,
        ordinals: &[u64],
    ) -> ContentResult<()> {
        // An item that cannot be read ends the job after the items before it
        // were checked: an earlier item's refusal still comes first.
        let mut later = None;
        let mut head = self.head;
        let mut keys = Vec::with_capacity(ordinals.len());
        for ordinal in ordinals {
            match head.checked_add(1) {
                Some(next) if next == *ordinal && next <= self.tail => {}
                Some(_) => later = Some(ContentError::InvalidRecord("filesystem release FIFO")),
                None => later = Some(ContentError::LengthOverflow),
            }
            if later.is_some() {
                break;
            }
            head = *ordinal;
            keys.push(wire::key(wire::WORK, *ordinal));
        }
        let mut items = Vec::with_capacity(keys.len());
        if !keys.is_empty() {
            for (ordinal, old) in ordinals.iter().zip(reducer.state.read_keys(&keys)?) {
                let item = old
                    .ok_or(ContentError::InvalidRecord(
                        "filesystem release work missing",
                    ))
                    .and_then(|old| Ok((wire::Item::decode(&old)?, old)));
                match item {
                    Ok((item, old)) => items.push((*ordinal, item, old)),
                    Err(error) => {
                        later = Some(error);
                        break;
                    }
                }
            }
        }
        let keys = items
            .iter()
            .flat_map(|(_, item, _)| {
                [wire::NODE, REBUILT_ROOT].map(|kind| wire::key(kind, item.serial))
            })
            .collect::<Vec<_>>();
        let mut states = reducer.state.read_keys(&keys)?.into_iter();
        let mut changes = Vec::with_capacity(3 * items.len());
        let mut depth = self.depth;
        for (ordinal, item, old) in items {
            let mut next = || states.next().ok_or(ContentError::UnexpectedEof);
            let (node, rebuilt) = (next()?, next()?);
            let base = item
                .base
                .ok_or(ContentError::InvalidRecord("released new inode"))?;
            let value = reducer.last_value(item.serial, base, rebuilt)?;
            let node = node.ok_or(ContentError::InvalidRecord(
                "filesystem release node missing",
            ))?;
            if node != [1, 0] {
                return Err(ContentError::InvalidRecord("filesystem release node state"));
            }
            changes.push(wire::change(wire::WORK, ordinal, Some(old), None));
            let named = value.kind == InodeKind::Directory && value.content_root != self.empty;
            let state = if named {
                let accepted = value.content_root != base.content_root;
                if accepted {
                    objects.accepted_reader()?;
                }
                depth = depth.checked_add(1).ok_or(ContentError::LengthOverflow)?;
                let frame = wire::Frame {
                    serial: item.serial,
                    root: value.content_root,
                    accepted,
                    finished: false,
                    after: None,
                };
                changes.push(wire::change(wire::FRAME, depth, None, Some(frame.encode())));
                1
            } else {
                2
            };
            changes.push(wire::change(
                wire::NODE,
                item.serial,
                Some(node),
                Some(vec![1, state]),
            ));
        }
        if let Some(error) = later {
            return Err(error);
        }
        changes.sort_by_key(|change| change.key);
        reducer.state.apply(changes)?;
        self.depth = depth;
        self.head = head;
        self.work.peak_depth = self
            .work
            .peak_depth
            .max(usize::try_from(depth).map_err(|_| ContentError::LengthOverflow)?);
        Ok(())
    }
    fn page(
        &mut self,
        objects: &FilesystemObjects<'_>,
        table: InodeTable,
        reducer: &mut IndexedReducer<'_, '_>,
    ) -> ContentResult<()> {
        let mut old =
            reducer
                .state
                .read(wire::FRAME, self.depth)?
                .ok_or(ContentError::InvalidRecord(
                    "filesystem release frame missing",
                ))?;
        let mut frame = wire::Frame::decode(&old)?;
        if frame.finished {
            let node = reducer.state.read(wire::NODE, frame.serial)?.ok_or(
                ContentError::InvalidRecord("filesystem release node missing"),
            )?;
            if node != [1, 1] {
                return Err(ContentError::InvalidRecord("filesystem release node state"));
            }
            reducer.state.apply(vec![
                wire::change(wire::FRAME, self.depth, Some(old), None),
                wire::change(wire::NODE, frame.serial, Some(node), Some(vec![1, 2])),
            ])?;
            self.depth = self
                .depth
                .checked_sub(1)
                .ok_or(ContentError::LengthOverflow)?;
            return Ok(());
        }
        let reader = if frame.accepted {
            objects.accepted_reader()?
        } else {
            objects.base_reader()
        };
        let page = list_after(
            reader,
            DirectoryRoot(frame.root),
            frame.after.as_ref(),
            64,
            crate::filesystem::limits::MAXIMUM_PAGE_BYTES,
            &mut DirectoryReadWork::default(),
        )?;
        self.work.pages = self.work.pages.saturating_add(1);
        self.work.entries = self.work.entries.saturating_add(page.entries.len() as u64);
        if page.entries.is_empty() {
            if page.continuation.is_some() {
                return Err(ContentError::InvalidRecord(
                    "filesystem release continuation",
                ));
            }
            frame.finished = true;
            reducer.state.apply(vec![wire::change(
                wire::FRAME,
                self.depth,
                Some(old),
                Some(frame.encode()),
            )])?;
            return Ok(());
        }
        let serials = page
            .entries
            .iter()
            .map(|(_, serial)| *serial)
            .collect::<Vec<_>>();
        let bases = lookup_many(
            objects.base_reader(),
            table,
            &serials,
            &mut InodeReadWork::default(),
        )?;
        self.work.base_records = self.work.base_records.saturating_add(serials.len() as u64);
        let last = page.entries.len() - 1;
        for (index, (name, serial)) in page.entries.into_iter().enumerate() {
            if frame.after.as_ref().is_some_and(|after| after >= &name) {
                return Err(ContentError::NonCanonicalOrdering);
            }
            let base = bases[index].ok_or(ContentError::InvalidRecord("released child"))?;
            let transition = reducer.prepare_removed(serial)?;
            let count = transition.after.count(base.namespace_ref_count)?;
            let before_count = transition.before.count(base.namespace_ref_count)?;
            frame.after = Some(name);
            frame.finished = index == last && page.continuation.is_none();
            let after = frame.encode();
            let mut extra = vec![wire::change(
                wire::FRAME,
                self.depth,
                Some(old),
                Some(after.clone()),
            )];
            let tail = self.child(reducer, serial, base, (before_count, count), &mut extra)?;
            // Row decrement, child work publication and exact name progress are
            // one all-guards-before-effects job. No consumed input
            // is deleted first and a refusal is never replayed.
            reducer.apply_transition(transition, extra)?;
            self.tail = tail;
            old = after;
            self.work.released = self.work.released.saturating_add(1);
        }
        self.work.traversed_directories = self.work.traversed_directories.saturating_add(1);
        Ok(())
    }
    fn child(
        &self,
        reducer: &IndexedReducer<'_, '_>,
        serial: u64,
        base: InodeValue,
        counts: (u64, u64),
        changes: &mut Vec<ConstructionRecordChange>,
    ) -> ContentResult<u64> {
        if counts.1 != 0 || reducer.last_value(serial, base, None)?.kind != InodeKind::Directory {
            return Ok(self.tail);
        }
        if let Some(node) = reducer.state.read(wire::NODE, serial)? {
            if node.len() != 2 || node[0] != 1 || node[1] > 2 {
                return Err(ContentError::InvalidRecord("filesystem release node state"));
            }
            // Already transferred/queued means no second traversal of the same
            // directory identity; its count row still records every decrement.
            changes.push(wire::change(
                wire::NODE,
                serial,
                Some(node.clone()),
                Some(node),
            ));
            return Ok(self.tail);
        }
        if counts.0 == 0 {
            return Err(ContentError::InvalidRecord(
                "filesystem release node missing",
            ));
        }
        let tail = self
            .tail
            .checked_add(1)
            .ok_or(ContentError::LengthOverflow)?;
        changes.push(wire::change(
            wire::WORK,
            tail,
            None,
            Some(
                wire::Item {
                    serial,
                    base: Some(base),
                }
                .encode(),
            ),
        ));
        changes.push(wire::change(wire::NODE, serial, None, Some(vec![1, 0])));
        Ok(tail)
    }
}
