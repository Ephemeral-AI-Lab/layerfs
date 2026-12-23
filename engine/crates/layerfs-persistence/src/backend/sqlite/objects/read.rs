//! Read budgets are checked before any BLOB is acquired into the result buffer.
use crate::backend::error::BackendError;
use crate::backend::metadata_locations::info;
use crate::backend::seam::Param;
use crate::backend::sqlite::session::rows;
use crate::backend::Transaction;
use layerfs_storage::{policy, port::*};
use std::collections::BTreeSet;
use std::time::Instant;
pub(crate) fn read(
    tx: &Transaction<'_>,
    ids: &[i64],
    out: &mut Vec<PersistedPack>,
) -> Result<(), PersistenceError> {
    if ids.len() > policy::READ_OBJECT_LIMIT || ids.iter().any(|id| *id <= 0) {
        return Err(PersistenceError::Malformed);
    }
    let ids: Vec<_> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut descriptors = Vec::new();
    let mut total = 0usize;
    for page in ids.chunks(tx.input_limit(1, 128, 2)?) {
        let sql = format!(
            "SELECT pack_id,domain,CASE WHEN (CASE WHEN typeof(digest)='blob' THEN length(digest) ELSE NULL END)=32 THEN digest END,length FROM pack WHERE pack_id IN({}) ORDER BY pack_id",
            std::iter::repeat_n("?", page.len())
                .collect::<Vec<_>>()
                .join(",")
        );
        for r in tx.query(&sql, page.iter().map(|id| Param::I64(*id)).collect())? {
            let descriptor = info(&r, 0)?;
            total = total
                .checked_add(descriptor.length)
                .ok_or(BackendError::Capacity)?;
            descriptors.push(descriptor);
        }
    }
    if descriptors.len() != ids.len() {
        return Err(PersistenceError::Missing);
    }
    if total > policy::DEPENDENCY_PACK_CACHE_BYTES
        && !(ids.len() == 1 && total <= policy::SINGLETON_PACK_LIMIT)
    {
        return Err(BackendError::Capacity.into());
    }
    if descriptors.len() == 1 {
        let info = descriptors.pop().expect("single descriptor");
        if tx.layout().uses_units() {
            out.push(super::units::whole(tx, info)?);
        } else {
            let mut rows = tx.query(
                "SELECT CASE WHEN (CASE WHEN typeof(body)='blob' THEN length(body) ELSE NULL END)=?2 THEN body END FROM pack WHERE pack_id=?1",
                vec![Param::I64(info.pack_id), Param::I64(info.length as i64)],
            )?;
            let body: Vec<u8> = rows
                .first_mut()
                .ok_or(PersistenceError::Missing)?
                .take_bytes(0)?;
            out.push(PersistedPack::authenticate(info, body)?);
        }
        return Ok(());
    }
    let mut raw: Vec<(layerfs_storage::location::PackInfo, Vec<u8>)> =
        Vec::with_capacity(descriptors.len());
    if tx.layout().uses_units() {
        for info in descriptors {
            let body = super::units::whole_bytes(tx, info)?;
            raw.push((info, body));
        }
    } else {
        let mut cursor = 0usize;
        for page in descriptors.chunks(tx.input_limit(1, 128, 2)?) {
            let sql = format!(
                "SELECT pack_id,CASE WHEN (CASE WHEN typeof(body)='blob' THEN length(body) ELSE NULL END)=length THEN body END FROM pack WHERE pack_id IN({}) ORDER BY pack_id",
                std::iter::repeat_n("?", page.len())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let mut rows = tx.query(&sql, page.iter().map(|d| Param::I64(d.pack_id)).collect())?;
            if rows.len() != page.len() {
                return Err(PersistenceError::Missing);
            }
            for (row, info) in rows.iter_mut().zip(page.iter().copied()) {
                let row_id: i64 = row.get(0).map_err(|_| PersistenceError::Malformed)?;
                if row_id != info.pack_id {
                    return Err(PersistenceError::Malformed);
                }
                let body = row.take_bytes(1)?;
                if body.len() != info.length {
                    return Err(PersistenceError::Malformed);
                }
                raw.push((info, body));
                cursor += 1;
            }
        }
        if cursor != descriptors.len() {
            return Err(PersistenceError::Missing);
        }
    }
    if total <= 64 * 1024 {
        for (info, body) in raw {
            out.push(PersistedPack::authenticate(info, body)?);
        }
        return Ok(());
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 6)
        .min(raw.len());
    let chunk_size = raw.len().div_ceil(workers);
    let mut batches: Vec<Vec<(layerfs_storage::location::PackInfo, Vec<u8>)>> =
        Vec::with_capacity(workers);
    let mut raw_iter = raw.into_iter();
    loop {
        let batch: Vec<_> = raw_iter.by_ref().take(chunk_size).collect();
        if batch.is_empty() {
            break;
        }
        batches.push(batch);
    }
    let mut verified: Vec<Vec<Result<PersistedPack, PersistenceError>>> =
        (0..batches.len()).map(|_| Vec::new()).collect();
    std::thread::scope(|scope| -> Result<(), PersistenceError> {
        let mut iter = batches.into_iter().zip(verified.iter_mut());
        let first = iter.next();
        for (idx, (batch, out_slot)) in iter.enumerate() {
            std::thread::Builder::new()
                .name(format!("layerfs-pack-auth-{}", idx + 1))
                .spawn_scoped(scope, move || {
                    *out_slot = batch
                        .into_iter()
                        .map(|(info, body)| PersistedPack::authenticate(info, body))
                        .collect();
                })
                .map_err(|_| PersistenceError::from(BackendError::Capacity))?;
        }
        if let Some((batch, out_slot)) = first {
            *out_slot = batch
                .into_iter()
                .map(|(info, body)| PersistedPack::authenticate(info, body))
                .collect();
        }
        Ok(())
    })?;
    for batch in verified {
        for pack in batch {
            out.push(pack?);
        }
    }
    Ok(())
}

/// The bounded control/directory prefix of one pack and its declared length.
///
/// The pack directory sits at the head of the body, so a metadata-only scan
/// reads at most `limit` bytes instead of the rest of the pack. A pack shorter
/// than `limit` comes whole; the declared length is returned separately so the
/// caller can still parse the header against it.
pub(crate) fn prefix(
    tx: &Transaction<'_>,
    id: i64,
    limit: usize,
) -> Result<Option<(usize, Vec<u8>)>, PersistenceError> {
    if id <= 0 || limit == 0 {
        return Err(PersistenceError::Malformed);
    }
    if tx.layout().uses_units() {
        // A unit-layout pack keeps its header and directory in `control`; that
        // column is exactly the bounded prefix, so no body range is read.
        let mut rows = tx.query(
            "SELECT length,control FROM pack WHERE pack_id=?",
            vec![Param::I64(id)],
        )?;
        let Some(row) = rows.pop() else {
            return Ok(None);
        };
        let length = row.get::<i64>(0).map_err(|_| PersistenceError::Malformed)?;
        let control = row
            .get::<Vec<u8>>(1)
            .map_err(|_| PersistenceError::Malformed)?;
        let length = usize::try_from(length).map_err(|_| PersistenceError::Malformed)?;
        if control.len() > limit {
            return Err(PersistenceError::Malformed);
        }
        return Ok(Some((length, control)));
    }
    // Incremental BLOB I/O, not `substr(body,1,?)`: SQLite loads a column's
    // whole overflow chain before a function sees it, so that statement read
    // every pack body to return its first bytes.
    let mut rows = tx.query(
        "SELECT length FROM pack WHERE pack_id=?",
        vec![Param::I64(id)],
    )?;
    let Some(row) = rows.pop() else {
        return Ok(None);
    };
    let length = row.get::<i64>(0).map_err(|_| PersistenceError::Malformed)?;
    let length = usize::try_from(length).map_err(|_| PersistenceError::Malformed)?;
    tx.work.borrow_mut().blob_open_calls += 1;
    let blob = tx
        .connection
        .blob_open("main", "pack", "body", id, true)
        .map_err(rows::error)?;
    let read = if blob.len() != length {
        Err(PersistenceError::Malformed)
    } else {
        head(tx, &blob, limit)
    };
    closed(tx, blob, read).map(|body| Some((length, body)))
}

/// The first `limit` bytes of the body `blob` is open on.
fn head(
    tx: &Transaction<'_>,
    blob: &rusqlite::blob::Blob<'_>,
    limit: usize,
) -> Result<Vec<u8>, PersistenceError> {
    let mut body = vec![0; blob.len().min(limit)];
    {
        let mut work = tx.work.borrow_mut();
        work.blob_read_calls += 1;
        work.blob_requested_bytes += body.len() as u64;
    }
    let start = Instant::now();
    let read = blob.read_at_exact(&mut body, 0).map_err(rows::error);
    let mut work = tx.work.borrow_mut();
    work.blob_read_ns += start.elapsed().as_nanos() as u64;
    read?;
    work.blob_read_bytes += body.len() as u64;
    Ok(body)
}

/// Closes `blob` and keeps an unproven outcome ahead of any other failure.
fn closed<T>(
    tx: &Transaction<'_>,
    blob: rusqlite::blob::Blob<'_>,
    read: Result<T, PersistenceError>,
) -> Result<T, PersistenceError> {
    tx.work.borrow_mut().blob_close_calls += 1;
    let close: Result<(), PersistenceError> = blob.close().map_err(rows::error).map_err(Into::into);
    match (read, close) {
        (Err(PersistenceError::Uncertain), _) | (_, Err(PersistenceError::Uncertain)) => {
            Err(PersistenceError::Uncertain)
        }
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

/// The bounded prefixes of several packs, in `ids` order, through one BLOB
/// handle moved from row to row: no statement and no handle per pack.
pub(crate) fn prefixes(
    tx: &Transaction<'_>,
    ids: &[i64],
    limit: usize,
    out: &mut Vec<(usize, Vec<u8>)>,
) -> Result<(), PersistenceError> {
    if limit == 0 || ids.iter().any(|id| *id <= 0) {
        return Err(PersistenceError::Malformed);
    }
    let Some(first) = ids.first() else {
        return Ok(());
    };
    if tx.layout().uses_units() {
        for id in ids {
            out.push(prefix(tx, *id, limit)?.ok_or(PersistenceError::Missing)?);
        }
        return Ok(());
    }
    tx.work.borrow_mut().blob_open_calls += 1;
    let mut blob = tx
        .connection
        .blob_open("main", "pack", "body", *first, true)
        .map_err(rows::error)?;
    let read = (|| {
        for (index, id) in ids.iter().enumerate() {
            if index > 0 {
                tx.work.borrow_mut().blob_reopen_calls += 1;
                blob.reopen(*id).map_err(rows::error)?;
            }
            out.push((blob.len(), head(tx, &blob, limit)?));
        }
        Ok(())
    })();
    closed(tx, blob, read)
}

/// The gap between two wanted ranges of one pack body that the mark reads
/// through rather than skips ([`crate::backend::Mechanics::pack_range_fill`]):
/// four database pages.
///
/// A body past its row's page is a chain of pages, and SQLite reads a chain
/// one page at a time. Skipping a page saves that page; it also ends the run
/// of consecutive page reads the operating system reads ahead of, so the
/// next page waits for the disk on its own. On a 4.9 GB Store whose chunk
/// records average 3.9 KB (about one record header on every page), reading
/// only the headers was one wait per page: 28.4 s for the header reads of a
/// mark from a cold file cache, against 13.4 s reading the groups through.
/// From a warm cache both took under 1 s. A gap wider than this is still
/// skipped, so a pack of large records costs its headers only.
pub(crate) const RANGE_FILL_BYTES: usize = 16 * 1024;

/// Selected ranges of several packs through one BLOB handle moved from row
/// to row. A pack's ranges ascend, so its overflow chain is followed once.
pub(crate) fn ranges(
    tx: &Transaction<'_>,
    requests: &[(i64, Vec<PackRange>)],
    out: &mut Vec<Vec<Vec<u8>>>,
) -> Result<(), PersistenceError> {
    let Some((first, _)) = requests.first() else {
        return Ok(());
    };
    if requests.iter().any(|(id, _)| *id <= 0) {
        return Err(PersistenceError::Malformed);
    }
    tx.work.borrow_mut().blob_open_calls += 1;
    let mut blob = tx
        .connection
        .blob_open("main", "pack", "body", *first, true)
        .map_err(rows::error)?;
    let read = (|| {
        for (index, (id, ranges)) in requests.iter().enumerate() {
            if index > 0 {
                tx.work.borrow_mut().blob_reopen_calls += 1;
                blob.reopen(*id).map_err(rows::error)?;
            }
            let mut bodies = Vec::with_capacity(ranges.len());
            let mut end = 0;
            for range in ranges {
                let stop = range
                    .offset
                    .checked_add(range.length)
                    .filter(|stop| range.length > 0 && range.offset >= end && *stop <= blob.len())
                    .ok_or(PersistenceError::Malformed)?;
                end = stop;
                let mut body = vec![0; range.length];
                {
                    let mut work = tx.work.borrow_mut();
                    work.blob_read_calls += 1;
                    work.blob_requested_bytes += body.len() as u64;
                }
                let start = Instant::now();
                let read = blob
                    .read_at_exact(&mut body, range.offset)
                    .map_err(rows::error);
                let mut work = tx.work.borrow_mut();
                work.blob_read_ns += start.elapsed().as_nanos() as u64;
                read?;
                work.blob_read_bytes += body.len() as u64;
                drop(work);
                bodies.push(body);
            }
            out.push(bodies);
        }
        Ok(())
    })();
    closed(tx, blob, read)
}
