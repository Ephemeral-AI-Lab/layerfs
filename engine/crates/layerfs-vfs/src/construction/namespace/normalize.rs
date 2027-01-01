//! Two captured passes that seal headers, typed values, fresh ranks and totals.
use super::{
    cursor::{header_rows, Window},
    inodes::{Builder, Known},
    records::{
        add, change, context, encode_value, key, number, Facts, Shared, Totals, CONTEXT, HEADER,
        VALUE,
    },
    small_files::SmallFiles,
};
use crate::construction::outcome::nanos;
use crate::{
    base::Replaced, construction::file::Predecessor, BaseView, FileDigestRow,
    OverlayCapturedNamespace, OverlayOperationRecords, WorkspaceResult, FILE_DIGEST_WINDOW,
};
use layerfs_content::{
    filesystem::{FilesystemRead, PathName, Resolved},
    object::inode_leaf::InodeKind as CanonicalKind,
    ContentError, ContentResult, EditRecordChange, EditRecordExpected, FinalizedConsumer, ObjectId,
};
use layerfs_overlay::{DirectoryEntry, Inode, InodeKind, PAGE_ROWS, RECORD_ROWS};
use layerfs_telemetry::timer::{Active, TimingScope};
use std::time::Instant;

/// The changes of one guarded job: at most RECORD_ROWS of them, flushed strictly
/// ordered by kind and then serial, and always before the next captured page
/// is requested. Never a namespace-sized collection.
#[derive(Default)]
struct Writer {
    headers: Vec<EditRecordChange>,
    values: Vec<EditRecordChange>,
}
impl Writer {
    fn len(&self) -> usize {
        self.headers.len() + self.values.len()
    }
    /// One inode row adds at most a header and a value.
    fn reserve<
        P: OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    >(
        &mut self,
        shared: &Shared<'_, P, B>,
        rows: usize,
    ) -> ContentResult<()> {
        if self.len() + rows > RECORD_ROWS {
            self.flush(shared)?;
        }
        Ok(())
    }
    fn flush<
        P: OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    >(
        &mut self,
        shared: &Shared<'_, P, B>,
    ) -> ContentResult<()> {
        if self.len() == 0 {
            return Ok(());
        }
        let mut changes = Vec::with_capacity(self.len());
        changes.append(&mut self.headers);
        changes.append(&mut self.values);
        shared.borrow_mut().apply(changes)
    }
}
/// The unsealed context, guarded on absence: a second attempt in this scope
/// is refused by its original deciding record rather than merged.
pub(crate) fn begin<
    P: OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized,
>(
    shared: &Shared<'_, P, B>,
    facts: Facts,
) -> ContentResult<Vec<u8>> {
    let initial = context(facts, Totals::default(), false);
    shared
        .borrow_mut()
        .apply(vec![change(CONTEXT, 0, initial.clone())])?;
    Ok(initial)
}
/// Replaces exactly the unsealed context with the declared totals.
pub(crate) fn seal<
    P: OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized,
>(
    shared: &Shared<'_, P, B>,
    facts: Facts,
    totals: Totals,
    initial: Vec<u8>,
) -> ContentResult<Vec<u8>> {
    let sealed = context(facts, totals, true);
    shared.borrow_mut().apply(vec![EditRecordChange {
        key: key(CONTEXT, 0),
        expected: EditRecordExpected::ExactBytes(initial),
        value: Some(sealed.clone()),
    }])?;
    Ok(sealed)
}
/// Most same-path predecessors one attempt remembers: 16 bytes each, so at most
/// 1 MiB. A name past the bound is not looked up and offers its file no base:
/// the hint is advisory, and the bound keeps it from growing with the capture.
const SAME_PATH_HINTS: usize = 65_536;
/// The regular file the base tree holds at the path a fresh file now takes
/// (#88). `rm f` then writing `f`, as `git checkout` does, replaces a file
/// with no rename, so no predecessor is recorded; the file that held its name
/// is the closest earlier version there is. Pairs of (serial, base serial),
/// sorted by serial, the first name of a serial kept.
pub(crate) struct SamePath(Vec<(u64, u64)>);
impl SamePath {
    fn of(&self, serial: u64) -> Option<u64> {
        self.0
            .binary_search_by_key(&serial, |(fresh, _)| *fresh)
            .ok()
            .map(|at| self.0[at].1)
    }
}
/// The base serial of the regular file `parent` binds as `name` in the base,
/// for a name the capture binds to `serial` over a binding the lower view
/// held. A name the base does not bind, under a parent it does not hold as a
/// directory, or bound to another kind or to `serial` itself offers nothing;
/// any other base failure is the attempt's own.
fn same_path<
    P: OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized,
>(
    shared: &Shared<'_, P, B>,
    base: &BaseView,
    parent: u64,
    name: &PathName,
    serial: u64,
) -> ContentResult<Option<u64>> {
    match base.child(parent, name) {
        Ok(found) => Ok(replaced(&found, serial)),
        Err(ContentError::PathNotFound) | Err(ContentError::WrongLogicalRole) => Ok(None),
        Err(original) => Err(shared.borrow_mut().content(original)),
    }
}
/// The serial of `found` when it is a regular file other than `serial`.
fn replaced(found: &Resolved, serial: u64) -> Option<u64> {
    (found.value.kind == CanonicalKind::RegularFile && found.serial != serial)
        .then_some(found.serial)
}
/// [`same_path`] for one page's names, `(parent, name)` and the serial each
/// is bound to: looked up together when `batched`, else one at a time. The
/// answers join `hints` in name order, up to [`SAME_PATH_HINTS`] of them.
fn same_paths<
    P: OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized,
>(
    shared: &Shared<'_, P, B>,
    base: &BaseView,
    (names, serials): (Vec<(u64, PathName)>, Vec<u64>),
    batched: bool,
    hints: &mut Vec<(u64, u64)>,
) -> ContentResult<()> {
    if names.is_empty() || hints.len() >= SAME_PATH_HINTS {
        return Ok(());
    }
    if batched {
        add(
            &mut shared.borrow_mut().work.same_path_lookups,
            names.len() as u64,
        );
        let found = base
            .children(&names)
            .map_err(|original| shared.borrow_mut().content(original))?;
        let held = serials.into_iter().zip(found);
        let held = held.filter_map(|(serial, found)| Some((serial, replaced(&found?, serial)?)));
        hints.extend(held.take(SAME_PATH_HINTS - hints.len()));
        return Ok(());
    }
    for ((parent, name), serial) in names.iter().zip(serials) {
        if hints.len() >= SAME_PATH_HINTS {
            break;
        }
        add(&mut shared.borrow_mut().work.same_path_lookups, 1);
        if let Some(held) = same_path(shared, base, *parent, name, serial)? {
            hints.push((serial, held));
        }
    }
    Ok(())
}
/// One original captured page: its failure is retained, its window is checked.
fn page<P: OverlayOperationRecords + ?Sized, T, B: layerfs_content::IndexedEditBacking + ?Sized>(
    shared: &Shared<'_, P, B>,
    original: WorkspaceResult<Vec<T>>,
) -> ContentResult<Vec<T>> {
    let page = original.map_err(|original| shared.borrow_mut().original(original))?;
    let mut owner = shared.borrow_mut();
    if page.len() > PAGE_ROWS {
        return Err(owner.content(ContentError::InvalidRecord("captured namespace page shape")));
    }
    owner.work.largest_page = owner.work.largest_page.max(page.len() as u64);
    Ok(page)
}
/// One pass over every captured name: each parent's exact change count becomes
/// its header. The values pass takes that of a parent created and removed in the
/// capture away again: it meets the parent's row.
/// A name bound over one the lower view held also asks the base which file
/// held it, for the values pass to offer as a delta base (`SamePath`).
pub(crate) fn names<
    P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized,
>(
    provider: &P,
    shared: &Shared<'_, P, B>,
    facts: Facts,
    base: &BaseView,
    batched: bool,
) -> ContentResult<(u64, SamePath)> {
    let mut writer = Writer::default();
    let mut headers = 0_u64;
    let mut hints = Vec::new();
    let mut after: Option<(u64, Vec<u8>)> = None;
    let mut open: Option<(u64, u64)> = None;
    loop {
        shared.borrow().ready()?;
        add(&mut shared.borrow_mut().work.entry_pages, 1);
        let rows = page(
            shared,
            provider.captured_directory_entry_page(facts.reader, after.clone(), PAGE_ROWS),
        )?;
        // A short page ends a sealed sequence: no empty page job follows it.
        let last = rows.len() < PAGE_ROWS;
        let mut asked = (Vec::new(), Vec::new());
        for DirectoryEntry {
            parent,
            name,
            serial,
            inherited,
        } in rows
        {
            let ordered = match &after {
                None => parent != 0,
                Some((last, previous)) => (*last, previous.as_slice()) < (parent, name.as_slice()),
            };
            if !ordered {
                return Err(ContentError::InvalidRecord("captured name page order"));
            }
            // A name Content cannot represent ends the attempt with its error.
            let path = PathName::from_bytes(&name)?;
            add(&mut shared.borrow_mut().work.entry_rows, 1);
            if let (Some(serial), true) = (serial, inherited) {
                asked.0.push((parent, path));
                asked.1.push(serial);
            }
            open = match open {
                Some((current, changes)) if current == parent => Some((
                    current,
                    changes.checked_add(1).ok_or(ContentError::LengthOverflow)?,
                )),
                Some((current, changes)) => {
                    header(shared, &mut writer, current, changes)?;
                    headers += 1;
                    Some((parent, 1))
                }
                None => Some((parent, 1)),
            };
            after = Some((parent, name));
        }
        same_paths(shared, base, asked, batched, &mut hints)?;
        if last {
            break;
        }
        // Every header this page finished is applied before the next page is
        // requested: nothing pending crosses a page boundary.
        writer.flush(shared)?;
    }
    if let Some((current, changes)) = open {
        header(shared, &mut writer, current, changes)?;
        headers += 1;
    }
    writer.flush(shared)?;
    // Stable: a serial bound at two such names keeps the first, in name order.
    hints.sort_by_key(|(serial, _)| *serial);
    hints.dedup_by_key(|(serial, _)| *serial);
    Ok((headers, SamePath(hints)))
}
fn header<P: OverlayOperationRecords + ?Sized, B: layerfs_content::IndexedEditBacking + ?Sized>(
    shared: &Shared<'_, P, B>,
    writer: &mut Writer,
    parent: u64,
    changes: u64,
) -> ContentResult<()> {
    writer.reserve(shared, 1)?;
    writer.headers.push(change(HEADER, parent, number(changes)));
    add(&mut shared.borrow_mut().work.headers_written, 1);
    Ok(())
}
/// The headers of the names pass as the values pass meets their directories:
/// both go in serial order, so one window of them answers for the next ones too.
struct Headers(Option<Window<u64>>);
impl Headers {
    /// How many names of `directory` changed, if any did.
    fn of<P: OverlayOperationRecords + ?Sized, B: layerfs_content::IndexedEditBacking + ?Sized>(
        &mut self,
        shared: &Shared<'_, P, B>,
        directory: u64,
    ) -> ContentResult<Option<u64>> {
        add(&mut shared.borrow_mut().work.parent_points, 1);
        let answer = |window: &Window<u64>| window.answer(directory);
        if let Some(changes) = self.0.as_ref().and_then(answer) {
            return Ok(changes);
        }
        let window = Window::load(shared, HEADER, directory.checked_sub(1), header_rows)?;
        let changes = answer(&window).flatten();
        self.0 = Some(window);
        Ok(changes)
    }
}
/// Whether the immutable base must hold this row's inode.
fn stored(facts: Facts, inode: &Inode) -> bool {
    inode.serial == facts.root_serial
        || (inode.nlink != 0 && !facts.reader.created_above(inode.born))
}
/// Records the pending fresh files' digests in the Store, one window.
fn record_digests<
    P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized,
>(
    builder: &Builder<'_, '_, P, B>,
    pending: &mut Vec<FileDigestRow>,
) -> ContentResult<()> {
    if let (Some(digests), false) = (builder.digests, pending.is_empty()) {
        digests
            .record_file_digests(pending)
            .map_err(|original| builder.shared.borrow_mut().original(original))?;
        add(
            &mut builder.shared.borrow_mut().work.digests_recorded,
            pending.len() as u64,
        );
    }
    pending.clear();
    Ok(())
}
/// One pass over every captured inode in serial order. A page's base records
/// are one grouped demand; one file is under construction at a time. A fresh
/// file is offered the predecessor a rename recorded, else the file the base
/// held at its path (`same`).
pub(crate) fn values<
    P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized,
>(
    builder: &Builder<'_, '_, P, B>,
    consumer: &mut dyn FinalizedConsumer,
    timing: &TimingScope<'_, Active>,
    headers: u64,
    same: &SamePath,
) -> ContentResult<Totals> {
    let (provider, shared, facts) = (builder.provider, builder.shared, builder.facts);
    let client = builder.base.client();
    let mut base = FilesystemRead::new(client.as_ref(), builder.base.identity())?;
    let mut totals = Totals {
        headers,
        ..Totals::default()
    };
    let mut writer = Writer::default();
    let mut named = Headers(None);
    let mut pending = Vec::with_capacity(FILE_DIGEST_WINDOW);
    let mut after = 0_u64;
    loop {
        shared.borrow().ready()?;
        add(&mut shared.borrow_mut().work.inode_pages, 1);
        let started = Instant::now();
        let rows = page(shared, provider.captured_inode_page(facts.reader, after))?;
        let last = rows.len() < PAGE_ROWS;
        let mut demanded = Vec::with_capacity(rows.len());
        for inode in &rows {
            if inode.serial <= after {
                return Err(ContentError::InvalidRecord("captured inode page order"));
            }
            after = inode.serial;
            if stored(facts, inode) {
                demanded.push(inode.serial);
            }
        }
        let records = if demanded.is_empty() {
            Vec::new()
        } else {
            add(&mut shared.borrow_mut().work.base_lookups, 1);
            base.lookup_inodes(&demanded)?
        };
        // The overlay's digests of this page's fresh files, one demand. No
        // Store looks a smaller content up.
        let followed: Vec<u64> = match builder.digests {
            None => Vec::new(),
            Some(_) => rows
                .iter()
                .filter(|inode| {
                    inode.kind == InodeKind::File
                        && inode.nlink != 0
                        && inode.size >= layerfs_overlay::DIGEST_FLOOR
                        && inode.serial != facts.root_serial
                        && facts.reader.created_above(inode.born)
                })
                .map(|inode| inode.serial)
                .collect(),
        };
        let digests = if followed.is_empty() {
            Vec::new()
        } else {
            provider
                .captured_digests(facts.reader, &followed)
                .map_err(|original| shared.borrow_mut().original(original))?
        };
        if digests.len() != followed.len() {
            return Err(ContentError::InvalidRecord("captured digest page"));
        }
        // The files a rename may have put in place of others: their
        // predecessors are offered as delta bases (#352 F-063), a small
        // file's whole (#88) as a chunked file's chunks.
        let replacing: Vec<u64> = rows
            .iter()
            .filter(|inode| {
                inode.kind == InodeKind::File
                    && inode.nlink != 0
                    && inode.serial != facts.root_serial
                    && facts.reader.created_above(inode.born)
            })
            .map(|inode| inode.serial)
            .collect();
        let predecessors = if replacing.is_empty() {
            Vec::new()
        } else {
            provider
                .captured_predecessors(facts.reader, &replacing)
                .map_err(|original| shared.borrow_mut().original(original))?
        };
        if predecessors.len() != replacing.len() {
            return Err(ContentError::InvalidRecord("captured predecessor page"));
        }
        // The saved roots that already hold those bytes, one Store demand
        // per window.
        let contents: Vec<([u8; 32], u64)> = digests
            .iter()
            .flatten()
            .map(|captured| (captured.digest, captured.length))
            .collect();
        let mut saved = Vec::with_capacity(contents.len());
        if let Some(store) = builder.digests {
            for window in contents.chunks(FILE_DIGEST_WINDOW) {
                let roots = store
                    .file_roots(window)
                    .map_err(|original| shared.borrow_mut().original(original))?;
                if roots.len() != window.len() {
                    return Err(ContentError::InvalidRecord("saved file root page"));
                }
                saved.extend(roots);
            }
        }
        // A file whose bytes a saved root already holds is not constructed.
        let mut roots = saved.iter();
        let reused: Vec<u64> = followed
            .iter()
            .zip(&digests)
            .filter(|(_, captured)| captured.is_some())
            .filter_map(|(serial, _)| roots.next()?.map(|_| *serial))
            .collect();
        let mut sizes = rows.iter();
        let replaced: Vec<Replaced> = replacing
            .iter()
            .zip(&predecessors)
            .filter_map(|(serial, recorded)| {
                let size = sizes.find(|inode| inode.serial == *serial)?.size;
                let earlier = recorded.or_else(|| same.of(*serial))?;
                let serial = *serial;
                reused.binary_search(&serial).err().map(|_| Replaced {
                    serial,
                    size,
                    earlier,
                })
            })
            .collect();
        let mut predecessors = replacing.into_iter().zip(predecessors).peekable();
        let mut saved = saved.into_iter();
        let mut digests = followed.into_iter().zip(digests).peekable();
        add(&mut shared.borrow_mut().work.inode_page_ns, nanos(started));
        // The files the page's fresh ones replace, resolved together. First:
        // their bytes are done with once read, the base files' are not.
        let mut earlier = match builder.batched {
            true => {
                let threshold = builder.policy.small_file_threshold_bytes();
                let whole = builder.capacities.whole_file_raw_limit;
                let resolved = builder.base.earlier(&replaced, threshold, whole);
                Some(resolved.map_err(|original| shared.borrow_mut().original(original))?)
            }
            false => None,
        };
        // The page's base files: kept, or opened from one length demand and
        // fetched ahead together (#810 F5).
        let paired: Vec<_> = demanded
            .iter()
            .copied()
            .zip(records.iter().copied())
            .collect();
        let window = super::base_files::window(builder, &rows, &paired)?;
        let mut small = SmallFiles::of(&rows, facts, builder.policy);
        let mut bases = paired.into_iter();
        for inode in &rows {
            add(&mut shared.borrow_mut().work.inode_rows, 1);
            let root = inode.serial == facts.root_serial;
            let fresh = !root && facts.reader.created_above(inode.born);
            let directory = inode.kind == InodeKind::Directory;
            let changes = match fresh && directory {
                true => named.of(shared, inode.serial)?,
                false => None,
            };
            if !root && inode.nlink == 0 {
                // Unlinked while held, removed, or created and removed: absent
                // from the result, so nothing is declared and nothing is read.
                // Names left under a directory that came and went are nobody's;
                // a removed base directory keeps its whiteouts.
                if let Some(changes) = changes {
                    writer.reserve(shared, 1)?;
                    writer.headers.push(EditRecordChange {
                        key: key(HEADER, inode.serial),
                        expected: EditRecordExpected::ExactBytes(number(changes)),
                        value: None,
                    });
                    totals.headers -= 1;
                    add(&mut shared.borrow_mut().work.headers_dropped, 1);
                }
                add(&mut shared.borrow_mut().work.tombstones_skipped, 1);
                continue;
            }
            let record = if fresh {
                None
            } else {
                match bases.next() {
                    Some((serial, record)) if serial == inode.serial => record,
                    _ => return Err(ContentError::InvalidRecord("captured base inode demand")),
                }
            };
            let captured = digests
                .next_if(|(serial, _)| *serial == inode.serial)
                .and_then(|(_, captured)| captured);
            let reuse = match captured {
                Some(_) => saved
                    .next()
                    .ok_or(ContentError::InvalidRecord("saved file root page"))?
                    .map(|root| ObjectId::from_bytes(&root))
                    .transpose()?,
                None => None,
            };
            let known = match reuse {
                Some(root) => Known::Saved(root),
                None => small
                    .take(provider, shared, facts, inode.serial)?
                    .map_or(Known::Nothing, Known::Bytes),
            };
            let predecessor = predecessors
                .next_if(|(serial, _)| *serial == inode.serial)
                .and_then(|(_, predecessor)| predecessor)
                .or_else(|| fresh.then(|| same.of(inode.serial)).flatten());
            if predecessor.is_some() && inode.kind == InodeKind::File && reuse.is_none() {
                add(&mut shared.borrow_mut().work.predecessors_offered, 1);
            }
            let predecessor = match &mut earlier {
                Some(earlier) if fresh => {
                    let root = earlier.root(builder.base, inode.serial);
                    Predecessor::Root(root.map_err(|error| shared.borrow_mut().content(error))?)
                }
                _ => Predecessor::Serial(predecessor),
            };
            let value = builder.value(
                inode,
                record,
                fresh,
                known,
                predecessor,
                &window,
                consumer,
                timing,
            )?;
            // A root built from all of this file's bytes is recorded.
            if let (Some(captured), None) = (captured, reuse) {
                pending.push(FileDigestRow {
                    root: value.content_root.to_bytes(),
                    length: captured.length,
                    digest: captured.digest,
                });
                if pending.len() == FILE_DIGEST_WINDOW {
                    record_digests(builder, &mut pending)?;
                }
            }
            writer.reserve(shared, 2)?;
            let mut rank = None;
            if fresh {
                // A fresh directory nobody named still needs its empty page.
                if directory && changes.is_none() {
                    writer.headers.push(change(HEADER, inode.serial, number(0)));
                    totals.headers += 1;
                    add(&mut shared.borrow_mut().work.headers_written, 1);
                }
                rank = Some(totals.fresh);
                if totals.fresh == 0 {
                    totals.first_fresh = inode.serial;
                }
                totals.fresh += 1;
                add(&mut shared.borrow_mut().work.fresh_serials, 1);
            }
            let sealed = encode_value((rank, value));
            writer.values.push(change(VALUE, inode.serial, sealed));
            totals.values += 1;
            add(&mut shared.borrow_mut().work.values_written, 1);
        }
        if let Some(earlier) = &earlier {
            let mut owner = shared.borrow_mut();
            add(&mut owner.work.earlier_version_batches, earlier.batches);
        }
        // This page's values are applied before the next page is
        // requested: one captured page and its records are resident at a time.
        writer.flush(shared)?;
        if last {
            break;
        }
    }
    record_digests(builder, &mut pending)?;
    Ok(totals)
}
