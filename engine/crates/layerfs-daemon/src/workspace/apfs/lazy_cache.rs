//! Bounded Store reader caches for `LazyHttpServer`:
//! - 8 MiB single-flight window cache with lookahead prefetch for large files.
//! - 64 MiB byte-budgeted batched small-file cache (`<= 256 KiB`) with
//!   disk-order wave prefetch across parallel `AuxStoreReader` workers.
use super::synth::{LazyFileSource, LazyImageBacking};
use crate::store::{AuxStoreReader, BoundWorkspace};
use layerfs_content::{
    file::{
        mapping::{PageCache, RangeCursor},
        FileView,
    },
    AuthenticatedObjects, ObjectId,
};
use layerfs_telemetry::timer::Timing;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
};

pub(super) const WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const MAX_WINDOWS: usize = 16;
const PREFETCH_AHEAD: u64 = 8;
const MAX_VIEWS: usize = 16;

/// Files up to 256 KiB are served through the batched `SmallFileCache` instead
/// of per-file 8 MiB windows so 100k-tiny-file reads batch SQLite queries 256x.
pub(super) const SMALL_FILE_MAX: u64 = 256 * 1024;
const SMALL_CACHE_BYTES: usize = 64 * 1024 * 1024;
const SMALL_WAVE_MAX_FILES: usize = 128;
const SMALL_WAVE_MAX_BYTES: u64 = 2 * 1024 * 1024;
const SMALL_PREFETCH_WAVES: usize = 2;

pub(super) struct WorkerIo {
    aux: Option<AuxStoreReader>,
    aux_tried: bool,
    pages: PageCache,
}

impl WorkerIo {
    pub(super) fn new() -> Self {
        Self {
            aux: None,
            aux_tried: false,
            pages: PageCache::new(),
        }
    }

    fn ensure_aux_and_pages(
        &mut self,
        workspace: &BoundWorkspace,
    ) -> (Option<&AuxStoreReader>, &mut PageCache) {
        if !self.aux_tried {
            self.aux_tried = true;
            self.aux = workspace.open_aux_reader().ok().flatten();
        }
        (self.aux.as_ref(), &mut self.pages)
    }
}

type WindowKey = (ObjectId, u64);

struct WindowCacheState {
    entries: VecDeque<(WindowKey, Arc<Vec<u8>>)>,
    in_flight: HashSet<WindowKey>,
}

struct SmallCacheState {
    map: HashMap<ObjectId, Arc<[u8]>>,
    fifo: VecDeque<(ObjectId, usize)>,
    bytes: usize,
    in_flight: HashSet<ObjectId>,
}

#[derive(PartialEq, Eq)]
pub(super) enum PrefetchJob {
    LargeWindow(ObjectId, u64, u64),
    SmallWave(Vec<ObjectId>),
}

struct PrefetchState {
    queue: VecDeque<PrefetchJob>,
    stop: bool,
}

pub(super) struct LazyStoreReader {
    workspace: Arc<BoundWorkspace>,
    views: Mutex<VecDeque<(ObjectId, Arc<FileView>)>>,
    windows: (Mutex<WindowCacheState>, Condvar),
    small: (Mutex<SmallCacheState>, Condvar),
    prefetch: (Mutex<PrefetchState>, Condvar),
    small_pf_cursor: AtomicUsize,
    small_last_idx: AtomicUsize,
    small_seq_run: AtomicUsize,
}

impl LazyStoreReader {
    pub(super) fn new(workspace: Arc<BoundWorkspace>) -> Self {
        Self {
            workspace,
            views: Mutex::new(VecDeque::with_capacity(MAX_VIEWS)),
            windows: (
                Mutex::new(WindowCacheState {
                    entries: VecDeque::with_capacity(MAX_WINDOWS),
                    in_flight: HashSet::new(),
                }),
                Condvar::new(),
            ),
            small: (
                Mutex::new(SmallCacheState {
                    map: HashMap::with_capacity(4096),
                    fifo: VecDeque::with_capacity(4096),
                    bytes: 0,
                    in_flight: HashSet::new(),
                }),
                Condvar::new(),
            ),
            prefetch: (
                Mutex::new(PrefetchState {
                    queue: VecDeque::with_capacity(16),
                    stop: false,
                }),
                Condvar::new(),
            ),
            small_pf_cursor: AtomicUsize::new(0),
            small_last_idx: AtomicUsize::new(usize::MAX),
            small_seq_run: AtomicUsize::new(0),
        }
    }

    pub(super) fn push_prefetch_jobs(&self, jobs: Vec<PrefetchJob>) {
        if jobs.is_empty() {
            return;
        }
        if let Ok(mut pg) = self.prefetch.0.lock() {
            if !pg.stop {
                const CAP: usize = 8;
                for job in jobs {
                    let dup =
                        matches!(job, PrefetchJob::LargeWindow(..)) && pg.queue.contains(&job);
                    if !dup {
                        while pg.queue.len() >= CAP {
                            pg.queue.pop_front();
                        }
                        pg.queue.push_back(job);
                    }
                }
                self.prefetch.1.notify_all();
            }
        }
    }

    fn schedule_large_prefetch(&self, root: ObjectId, file_size: u64, base_win: u64) {
        let mut to_add = Vec::with_capacity(PREFETCH_AHEAD as usize);
        {
            let guard = self.windows.0.lock().ok();
            for step in 1..=PREFETCH_AHEAD {
                let w = base_win + step;
                if w.saturating_mul(WINDOW_BYTES) >= file_size {
                    break;
                }
                let key = (root, w);
                if let Some(ref g) = guard {
                    if g.in_flight.contains(&key) || g.entries.iter().any(|(k, _)| *k == key) {
                        continue;
                    }
                }
                to_add.push(PrefetchJob::LargeWindow(root, file_size, w));
            }
        }
        self.push_prefetch_jobs(to_add);
    }

    /// Schedules disk-order lookahead waves of contiguous small-file extents
    /// ahead of `after_idx` ONLY once sequential forward streaming is detected,
    /// avoiding read amplification and lock contention on random/hash jumps.
    pub(super) fn schedule_small_prefetch(&self, backing: &LazyImageBacking, after_idx: usize) {
        let extents = &backing.extents;
        if after_idx >= extents.len() {
            return;
        }
        let prev = self.small_last_idx.swap(after_idx, Ordering::Relaxed);
        let forward = prev != usize::MAX
            && after_idx > prev
            && after_idx.saturating_sub(prev) <= SMALL_WAVE_MAX_FILES * 2;
        if forward {
            let run = self.small_seq_run.fetch_add(1, Ordering::Relaxed) + 1;
            if run < 2 {
                return;
            }
        } else {
            self.small_seq_run.store(0, Ordering::Relaxed);
            return;
        }

        let cur = self.small_pf_cursor.load(Ordering::Relaxed);
        let ahead = cur.saturating_sub(after_idx);
        if cur > after_idx && (SMALL_WAVE_MAX_FILES..SMALL_WAVE_MAX_FILES * 3).contains(&ahead) {
            return;
        }
        let start = if cur > after_idx && ahead < SMALL_WAVE_MAX_FILES * 3 {
            cur
        } else {
            after_idx
        };
        let mut pos = start;
        let mut waves: Vec<PrefetchJob> = Vec::with_capacity(SMALL_PREFETCH_WAVES);
        {
            let Ok(sg) = self.small.0.lock() else {
                return;
            };
            for _ in 0..SMALL_PREFETCH_WAVES {
                let mut wave: Vec<ObjectId> = Vec::new();
                let mut seen: HashSet<ObjectId> = HashSet::new();
                let mut wave_bytes = 0u64;
                while pos < extents.len() && wave.len() < SMALL_WAVE_MAX_FILES {
                    let ext = &extents[pos];
                    pos += 1;
                    if ext.file_size > SMALL_FILE_MAX {
                        continue;
                    }
                    let LazyFileSource::StoreRoot(root) = ext.source;
                    if sg.map.contains_key(&root)
                        || sg.in_flight.contains(&root)
                        || !seen.insert(root)
                    {
                        continue;
                    }
                    wave.push(root);
                    wave_bytes = wave_bytes.saturating_add(ext.file_size);
                    if wave_bytes >= SMALL_WAVE_MAX_BYTES {
                        break;
                    }
                }
                if !wave.is_empty() {
                    waves.push(PrefetchJob::SmallWave(wave));
                }
                if pos >= extents.len() {
                    break;
                }
            }
        }
        self.small_pf_cursor.store(pos, Ordering::Relaxed);
        self.push_prefetch_jobs(waves);
    }

    pub(super) fn stop_prefetch(&self) {
        if let Ok(mut pg) = self.prefetch.0.lock() {
            pg.stop = true;
            pg.queue.clear();
            self.prefetch.1.notify_all();
        }
    }

    pub(super) fn prefetch_loop(&self) {
        let (lock, cv) = &self.prefetch;
        let mut worker = WorkerIo::new();
        loop {
            let job = {
                let Ok(mut guard) = lock.lock() else { return };
                loop {
                    if guard.stop {
                        return;
                    }
                    if let Some(j) = guard.queue.pop_front() {
                        break j;
                    }
                    let Ok(g) = cv.wait(guard) else { return };
                    guard = g;
                }
            };
            match job {
                PrefetchJob::LargeWindow(root, sz, w) => {
                    let _ = self.read_window_inner(root, sz, w, false, &mut worker);
                }
                PrefetchJob::SmallWave(ids) => {
                    let _ = self.fetch_small_batch(&ids, &mut worker, false);
                }
            }
        }
    }

    /// Ensures every small-file extent in `backing.extents[first_idx..end_idx]`
    /// is cached. On a cache miss for small HTTP ranges, coalesces into an
    /// aligned 64-extent tile (`<= 512 KiB`) so both APFS hash-order `find` and
    /// lexicographic `git status` batch SQLite pack reads ~64x without
    /// cross-directory prefetch amplification.
    pub(super) fn ensure_small_range(
        &self,
        backing: &LazyImageBacking,
        first_idx: usize,
        end_idx: usize,
        worker: &mut WorkerIo,
    ) -> io::Result<()> {
        const TILE_FILES: usize = 32;
        const TILE_MAX_BYTES: u64 = 256 * 1024;
        let extents = &backing.extents;
        let mut any_miss = false;
        let mut exact_ids: Vec<ObjectId> = Vec::new();
        {
            let guard = self
                .small
                .0
                .lock()
                .map_err(|_| io::Error::other("small cache poisoned"))?;
            for ext in &extents[first_idx..end_idx] {
                if ext.file_size <= SMALL_FILE_MAX {
                    let LazyFileSource::StoreRoot(root) = ext.source;
                    if !guard.map.contains_key(&root) {
                        any_miss = true;
                        exact_ids.push(root);
                    }
                }
            }
        }
        if !any_miss {
            return Ok(());
        }
        if end_idx - first_idx >= TILE_FILES {
            return self.fetch_small_batch(&exact_ids, worker, true);
        }
        let tile_hi = (first_idx + TILE_FILES).max(end_idx).min(extents.len());
        let mut tile_ids: Vec<ObjectId> = Vec::with_capacity(tile_hi - first_idx);
        let mut tile_bytes = 0u64;
        for (i, ext) in extents[first_idx..tile_hi].iter().enumerate() {
            if ext.file_size > SMALL_FILE_MAX {
                continue;
            }
            let idx = first_idx + i;
            let required = idx < end_idx;
            if !required && tile_bytes.saturating_add(ext.file_size) > TILE_MAX_BYTES {
                continue;
            }
            tile_bytes = tile_bytes.saturating_add(ext.file_size);
            let LazyFileSource::StoreRoot(root) = ext.source;
            tile_ids.push(root);
        }
        self.fetch_small_batch(&tile_ids, worker, true)
    }

    /// Ensures every small-file `ObjectId` in `ids` is loaded in `SmallFileCache`
    /// using one batched SQLite read for all missing entries.
    pub(super) fn fetch_small_batch(
        &self,
        ids: &[ObjectId],
        worker: &mut WorkerIo,
        wait_peers: bool,
    ) -> io::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let (lock, cv) = &self.small;
        let mut to_fetch: Vec<ObjectId> = Vec::new();
        let mut wait_ids: Vec<ObjectId> = Vec::new();
        {
            let mut guard = lock
                .lock()
                .map_err(|_| io::Error::other("small cache poisoned"))?;
            for &id in ids {
                if guard.map.contains_key(&id) {
                    continue;
                }
                if guard.in_flight.contains(&id) {
                    if wait_peers {
                        wait_ids.push(id);
                    }
                    continue;
                }
                guard.in_flight.insert(id);
                to_fetch.push(id);
            }
        }

        let mut fetch_err: Option<io::Error> = None;
        if !to_fetch.is_empty() {
            let fetched = self.load_small_objects(&to_fetch, worker);
            let mut guard = lock
                .lock()
                .map_err(|_| io::Error::other("small cache poisoned"))?;
            for &id in &to_fetch {
                guard.in_flight.remove(&id);
            }
            match fetched {
                Ok(pairs) => {
                    for (id, bytes) in pairs {
                        if let std::collections::hash_map::Entry::Vacant(e) = guard.map.entry(id) {
                            let sz = bytes.len().max(64);
                            e.insert(bytes);
                            guard.fifo.push_back((id, sz));
                            guard.bytes = guard.bytes.saturating_add(sz);
                        }
                    }
                    while guard.bytes > SMALL_CACHE_BYTES {
                        let Some((old_id, old_sz)) = guard.fifo.pop_front() else {
                            break;
                        };
                        guard.map.remove(&old_id);
                        guard.bytes = guard.bytes.saturating_sub(old_sz);
                    }
                }
                Err(e) => fetch_err = Some(e),
            }
            cv.notify_all();
        }
        if let Some(e) = fetch_err {
            return Err(e);
        }

        if wait_peers && !wait_ids.is_empty() {
            let mut guard = lock
                .lock()
                .map_err(|_| io::Error::other("small cache poisoned"))?;
            while wait_ids.iter().any(|id| guard.in_flight.contains(id)) {
                guard = cv
                    .wait(guard)
                    .map_err(|_| io::Error::other("small cache poisoned"))?;
            }
        }
        Ok(())
    }

    fn load_small_objects(
        &self,
        ids: &[ObjectId],
        worker: &mut WorkerIo,
    ) -> io::Result<Vec<(ObjectId, Arc<[u8]>)>> {
        let op_fallback;
        let (aux_opt, _pages) = worker.ensure_aux_and_pages(&self.workspace);
        let objects: &dyn AuthenticatedObjects = match aux_opt {
            Some(aux) => aux,
            None => {
                op_fallback = self
                    .workspace
                    .operation()
                    .map_err(|e| io::Error::other(format!("lazy small operation: {e}")))?;
                op_fallback.ports()
            }
        };
        let raws = objects
            .read_canonical_batch(ids)
            .map_err(|e| io::Error::other(format!("lazy small batch read: {e}")))?;
        let mut out = Vec::with_capacity(ids.len());
        for (&root, canonical) in ids.iter().zip(raws) {
            let view = FileView::from_canonical(root, canonical)
                .map_err(|e| io::Error::other(format!("lazy small classify: {e}")))?;
            if let Ok(Some(whole)) = view.whole_file_bytes() {
                out.push((root, Arc::from(whole)));
            } else {
                let len = view.logical_len();
                let mut buf = Vec::with_capacity(len as usize);
                Timing::disabled("apfs.lazy.small", |scope| {
                    view.read_range(objects, 0..len, &mut buf, scope)
                })
                .0
                .map_err(|e| io::Error::other(format!("lazy small read_range: {e}")))?;
                out.push((root, Arc::from(buf)));
            }
        }
        Ok(out)
    }

    pub(super) fn get_small(&self, root: ObjectId, worker: &mut WorkerIo) -> io::Result<Arc<[u8]>> {
        if let Ok(guard) = self.small.0.lock() {
            if let Some(bytes) = guard.map.get(&root) {
                return Ok(bytes.clone());
            }
        }
        self.fetch_small_batch(&[root], worker, true)?;
        if let Ok(guard) = self.small.0.lock() {
            if let Some(bytes) = guard.map.get(&root) {
                return Ok(bytes.clone());
            }
        }
        // Evicted immediately under pressure; read directly once.
        let mut one = self.load_small_objects(&[root], worker)?;
        Ok(one
            .pop()
            .map(|(_, b)| b)
            .unwrap_or_else(|| Arc::from(&[][..])))
    }

    fn get_view(
        &self,
        root: ObjectId,
        objects: &dyn AuthenticatedObjects,
    ) -> io::Result<Arc<FileView>> {
        if let Ok(mut guard) = self.views.lock() {
            if let Some(pos) = guard.iter().position(|(id, _)| *id == root) {
                let item = guard.remove(pos).unwrap();
                let view = item.1.clone();
                guard.push_back(item);
                return Ok(view);
            }
        }
        let canonical = objects
            .read_canonical(root)
            .map_err(|e| io::Error::other(format!("lazy read root: {e}")))?;
        let view = Arc::new(
            FileView::from_canonical(root, canonical)
                .map_err(|e| io::Error::other(format!("lazy classify root: {e}")))?,
        );
        if let Ok(mut guard) = self.views.lock() {
            if !guard.iter().any(|(id, _)| *id == root) {
                if guard.len() >= MAX_VIEWS {
                    guard.pop_front();
                }
                guard.push_back((root, view.clone()));
            }
        }
        Ok(view)
    }

    pub(super) fn read_window(
        &self,
        root: ObjectId,
        file_size: u64,
        win_idx: u64,
        worker: &mut WorkerIo,
    ) -> io::Result<Arc<Vec<u8>>> {
        self.read_window_inner(root, file_size, win_idx, true, worker)
    }

    fn read_window_inner(
        &self,
        root: ObjectId,
        file_size: u64,
        win_idx: u64,
        allow_prefetch: bool,
        worker: &mut WorkerIo,
    ) -> io::Result<Arc<Vec<u8>>> {
        let key = (root, win_idx);
        let (lock, cv) = &self.windows;
        {
            let mut guard = lock
                .lock()
                .map_err(|_| io::Error::other("cache poisoned"))?;
            loop {
                if let Some(pos) = guard.entries.iter().position(|(k, _)| *k == key) {
                    let item = guard.entries.remove(pos).unwrap();
                    let data = item.1.clone();
                    guard.entries.push_back(item);
                    drop(guard);
                    if allow_prefetch {
                        self.schedule_large_prefetch(root, file_size, win_idx);
                    }
                    return Ok(data);
                }
                if !guard.in_flight.contains(&key) {
                    guard.in_flight.insert(key);
                    break;
                }
                guard = cv
                    .wait(guard)
                    .map_err(|_| io::Error::other("cache poisoned"))?;
            }
        }
        if allow_prefetch {
            self.schedule_large_prefetch(root, file_size, win_idx);
        }

        let fetched = (|| -> io::Result<Arc<Vec<u8>>> {
            let start = win_idx * WINDOW_BYTES;
            let end = (start + WINDOW_BYTES).min(file_size);
            let mut buf = Vec::with_capacity((end - start) as usize);
            let op_fallback;
            let (aux_opt, pages) = worker.ensure_aux_and_pages(&self.workspace);
            let objects: &dyn AuthenticatedObjects = match aux_opt {
                Some(aux) => aux,
                None => {
                    op_fallback = self
                        .workspace
                        .operation()
                        .map_err(|e| io::Error::other(format!("lazy store operation: {e}")))?;
                    op_fallback.ports()
                }
            };
            let view = self.get_view(root, objects)?;
            if let Ok(Some(state)) = view.file_state() {
                Timing::disabled("apfs.lazy.read", |scope| {
                    let mut cursor = RangeCursor::new(objects, state, pages, scope)?;
                    cursor.read_ahead_to(file_size);
                    cursor.read_segment(start..end, &mut buf, pages)?;
                    Ok::<(), layerfs_content::ContentError>(())
                })
                .0
                .map_err(|e| io::Error::other(format!("lazy read_segment: {e}")))?;
            } else {
                Timing::disabled("apfs.lazy.read", |scope| {
                    view.read_range(objects, start..end, &mut buf, scope)
                })
                .0
                .map_err(|e| io::Error::other(format!("lazy read_range: {e}")))?;
            }
            Ok(Arc::new(buf))
        })();

        if let Ok(mut guard) = lock.lock() {
            guard.in_flight.remove(&key);
            if let Ok(ref data) = fetched {
                if guard.entries.len() >= MAX_WINDOWS {
                    guard.entries.pop_front();
                }
                guard.entries.push_back((key, data.clone()));
            }
            cv.notify_all();
        }
        fetched
    }

    pub(super) fn copy_file_range(
        &self,
        root: ObjectId,
        file_size: u64,
        mut file_off: u64,
        dst: &mut [u8],
        worker: &mut WorkerIo,
    ) -> io::Result<()> {
        if file_size <= SMALL_FILE_MAX {
            let bytes = self.get_small(root, worker)?;
            let start = usize::try_from(file_off)
                .unwrap_or(bytes.len())
                .min(bytes.len());
            let take = (bytes.len() - start).min(dst.len());
            dst[..take].copy_from_slice(&bytes[start..start + take]);
            if take < dst.len() {
                dst[take..].fill(0);
            }
            return Ok(());
        }
        let mut written = 0usize;
        while written < dst.len() {
            let win_idx = file_off / WINDOW_BYTES;
            let win_off = (file_off % WINDOW_BYTES) as usize;
            let win = self.read_window(root, file_size, win_idx, worker)?;
            let avail = win.len().saturating_sub(win_off);
            let take = avail.min(dst.len() - written);
            if take == 0 {
                dst[written..].fill(0);
                break;
            }
            dst[written..written + take].copy_from_slice(&win[win_off..win_off + take]);
            written += take;
            file_off += take as u64;
        }
        Ok(())
    }
}
