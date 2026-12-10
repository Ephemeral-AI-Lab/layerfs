//! Multithreaded loopback HTTP/1.1 Keep-Alive Range server backing
//! zero-materialization `DiskImages2` APFSX mounts.
//!
//! Serves synthesized APFSX metadata blocks directly from RAM and file data
//! extents lazily from the LayerFS Store through a bounded 64 MiB (16 × 4 MiB)
//! single-flight window cache with parallel multi-reader lookahead prefetch.
use super::{
    synth::{LazyExtent, LazyFileSource, LazyImageBacking},
    synth_btree::BLK_SIZE,
};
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
    collections::{HashSet, VecDeque},
    io::{self, IoSlice, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
};

const WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const MAX_WINDOWS: usize = 16;
const PREFETCH_AHEAD: u64 = 8;
const MAX_VIEWS: usize = 16;
const STREAM_CHUNK: usize = 4 * 1024 * 1024;

struct WorkerIo {
    aux: Option<AuxStoreReader>,
    aux_tried: bool,
    pages: PageCache,
}

impl WorkerIo {
    fn new() -> Self {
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

struct PrefetchState {
    queue: VecDeque<(ObjectId, u64, u64)>,
    stop: bool,
}

struct LazyStoreReader {
    workspace: Arc<BoundWorkspace>,
    views: Mutex<VecDeque<(ObjectId, Arc<FileView>)>>,
    windows: (Mutex<WindowCacheState>, Condvar),
    prefetch: (Mutex<PrefetchState>, Condvar),
}

impl LazyStoreReader {
    fn new(workspace: Arc<BoundWorkspace>) -> Self {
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
            prefetch: (
                Mutex::new(PrefetchState {
                    queue: VecDeque::with_capacity(PREFETCH_AHEAD as usize * 2),
                    stop: false,
                }),
                Condvar::new(),
            ),
        }
    }

    fn schedule_prefetch(&self, root: ObjectId, file_size: u64, base_win: u64) {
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
                to_add.push((root, file_size, w));
            }
        }
        if to_add.is_empty() {
            return;
        }
        if let Ok(mut pg) = self.prefetch.0.lock() {
            if !pg.stop {
                let cap = PREFETCH_AHEAD as usize;
                for job in to_add {
                    if !pg.queue.contains(&job) {
                        while pg.queue.len() >= cap {
                            pg.queue.pop_front();
                        }
                        pg.queue.push_back(job);
                    }
                }
                self.prefetch.1.notify_all();
            }
        }
    }

    fn stop_prefetch(&self) {
        if let Ok(mut pg) = self.prefetch.0.lock() {
            pg.stop = true;
            pg.queue.clear();
            self.prefetch.1.notify_all();
        }
    }

    fn prefetch_loop(&self) {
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
            let _ = self.read_window_inner(job.0, job.1, job.2, false, &mut worker);
        }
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

    fn read_window(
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
                        self.schedule_prefetch(root, file_size, win_idx);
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
        // Trigger lookahead immediately while this miss is being fetched so
        // peer prefetch workers saturate all cores without waiting on window 0.
        if allow_prefetch {
            self.schedule_prefetch(root, file_size, win_idx);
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

    fn copy_file_range(
        &self,
        root: ObjectId,
        file_size: u64,
        mut file_off: u64,
        dst: &mut [u8],
        worker: &mut WorkerIo,
    ) -> io::Result<()> {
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

struct SharedState {
    backing: Arc<LazyImageBacking>,
    reader: LazyStoreReader,
    stop: AtomicBool,
    sockets: Mutex<Vec<TcpStream>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

enum DirectSlice {
    One(Arc<Vec<u8>>, usize, usize),
    Two(Arc<Vec<u8>>, usize, Arc<Vec<u8>>, usize),
}

const INITIAL_PREFETCH_WINDOWS: usize = 4;

impl SharedState {
    fn seed_initial_prefetch(&self) {
        let mut jobs: Vec<(ObjectId, u64, u64)> = Vec::with_capacity(INITIAL_PREFETCH_WINDOWS);
        for ext in &self.backing.extents {
            if jobs.len() >= INITIAL_PREFETCH_WINDOWS {
                break;
            }
            let LazyFileSource::StoreRoot(root) = ext.source;
            let start_win = ext.file_offset / WINDOW_BYTES;
            let end_byte = ext
                .file_offset
                .saturating_add(ext.num_blocks * (BLK_SIZE as u64))
                .min(ext.file_size);
            let end_win = end_byte.div_ceil(WINDOW_BYTES);
            for w in start_win..end_win {
                let job = (root, ext.file_size, w);
                if !jobs.contains(&job) {
                    jobs.push(job);
                    if jobs.len() >= INITIAL_PREFETCH_WINDOWS {
                        break;
                    }
                }
            }
        }
        if jobs.is_empty() {
            return;
        }
        if let Ok(mut pg) = self.reader.prefetch.0.lock() {
            if !pg.stop {
                for job in jobs {
                    pg.queue.push_back(job);
                }
                self.reader.prefetch.1.notify_all();
            }
        }
    }

    /// Zero-copy fast path when `[start..start+len]` lies entirely inside one
    /// file extent (not overlapping any metadata block) and spans one or two
    /// adjacent 4 MiB cache windows.
    fn try_direct_slice(
        &self,
        start: u64,
        len: u64,
        worker: &mut WorkerIo,
    ) -> Option<io::Result<DirectSlice>> {
        if len == 0 {
            return None;
        }
        let end = start.checked_add(len)?;
        let start_blk = start / (BLK_SIZE as u64);
        let end_blk = end.div_ceil(BLK_SIZE as u64);
        if self
            .backing
            .meta_blocks
            .range(start_blk..end_blk)
            .next()
            .is_some()
        {
            return None;
        }
        let extents = &self.backing.extents;
        let idx = extents.partition_point(|e| e.start_block + e.num_blocks <= start_blk);
        let ext = extents.get(idx)?;
        let ext_start = ext.start_block * (BLK_SIZE as u64);
        let valid_bytes = ext
            .file_size
            .saturating_sub(ext.file_offset)
            .min(ext.num_blocks * (BLK_SIZE as u64));
        if start < ext_start || end > ext_start + valid_bytes {
            return None;
        }
        let file_off = ext.file_offset + (start - ext_start);
        let LazyFileSource::StoreRoot(root) = &ext.source;
        let w0 = file_off / WINDOW_BYTES;
        let w1 = (file_off + len - 1) / WINDOW_BYTES;
        let win_off = (file_off % WINDOW_BYTES) as usize;
        if w0 == w1 {
            match self.reader.read_window(*root, ext.file_size, w0, worker) {
                Ok(win) if win_off + len as usize <= win.len() => {
                    Some(Ok(DirectSlice::One(win, win_off, win_off + len as usize)))
                }
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            }
        } else if w0 + 1 == w1 {
            let win0 = match self.reader.read_window(*root, ext.file_size, w0, worker) {
                Ok(w) => w,
                Err(e) => return Some(Err(e)),
            };
            if win_off >= win0.len() {
                return None;
            }
            let first_take = win0.len() - win_off;
            let second_take = (len as usize).checked_sub(first_take)?;
            let win1 = match self.reader.read_window(*root, ext.file_size, w1, worker) {
                Ok(w) => w,
                Err(e) => return Some(Err(e)),
            };
            if second_take <= win1.len() {
                Some(Ok(DirectSlice::Two(win0, win_off, win1, second_take)))
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Fills `dst` with exact virtual disk bytes starting at byte offset `start`.
    fn fill_range(&self, start: u64, dst: &mut [u8], worker: &mut WorkerIo) -> io::Result<()> {
        dst.fill(0);
        let len = dst.len() as u64;
        if len == 0 {
            return Ok(());
        }
        let end = start.saturating_add(len);
        let start_blk = start / (BLK_SIZE as u64);
        let end_blk = end.div_ceil(BLK_SIZE as u64);

        // 1. Copy any overlapping synthesized/template metadata blocks.
        for (&blk, data) in self.backing.meta_blocks.range(start_blk..end_blk) {
            let blk_start = blk * (BLK_SIZE as u64);
            let blk_end = blk_start + (BLK_SIZE as u64);
            let ov_start = start.max(blk_start);
            let ov_end = end.min(blk_end);
            if ov_start < ov_end {
                let src_off = (ov_start - blk_start) as usize;
                let dst_off = (ov_start - start) as usize;
                let n = (ov_end - ov_start) as usize;
                dst[dst_off..dst_off + n].copy_from_slice(&data[src_off..src_off + n]);
            }
        }

        // 2. Copy any overlapping file data extents via binary search.
        let extents = &self.backing.extents;
        if extents.is_empty() {
            return Ok(());
        }
        let mut idx = extents.partition_point(|e| e.start_block + e.num_blocks <= start_blk);
        while idx < extents.len() {
            let ext: &LazyExtent = &extents[idx];
            if ext.start_block >= end_blk {
                break;
            }
            let ext_disk_start = ext.start_block * (BLK_SIZE as u64);
            let valid_bytes = ext
                .file_size
                .saturating_sub(ext.file_offset)
                .min(ext.num_blocks * (BLK_SIZE as u64));
            let ext_valid_end = ext_disk_start + valid_bytes;
            let ov_start = start.max(ext_disk_start);
            let ov_end = end.min(ext_valid_end);
            if ov_start < ov_end {
                let file_off = ext.file_offset + (ov_start - ext_disk_start);
                let dst_off = (ov_start - start) as usize;
                let n = (ov_end - ov_start) as usize;
                let LazyFileSource::StoreRoot(root) = &ext.source;
                self.reader.copy_file_range(
                    *root,
                    ext.file_size,
                    file_off,
                    &mut dst[dst_off..dst_off + n],
                    worker,
                )?;
            }
            idx += 1;
        }
        Ok(())
    }
}

/// Running loopback HTTP/1.1 Range server for one lazy APFSX Workspace.
pub(crate) struct LazyHttpServer {
    addr: SocketAddr,
    state: Arc<SharedState>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    prefetch_threads: Mutex<Vec<JoinHandle<()>>>,
}

impl LazyHttpServer {
    /// Starts the loopback HTTP/1.1 server on an ephemeral `127.0.0.1` port.
    pub(crate) fn start(
        backing: Arc<LazyImageBacking>,
        workspace: Arc<BoundWorkspace>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("bind lazy apfs http server: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("lazy apfs http addr: {e}"))?;
        let state = Arc::new(SharedState {
            backing,
            reader: LazyStoreReader::new(workspace),
            stop: AtomicBool::new(false),
            sockets: Mutex::new(Vec::new()),
            workers: Mutex::new(Vec::new()),
        });
        let pf_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 4);
        let mut pf_handles = Vec::with_capacity(pf_count);
        for idx in 0..pf_count {
            let st_pf = state.clone();
            match std::thread::Builder::new()
                .name(format!("layerfs-apfs-prefetch-{idx}"))
                .spawn(move || st_pf.reader.prefetch_loop())
            {
                Ok(h) => pf_handles.push(h),
                Err(e) => {
                    state.reader.stop_prefetch();
                    for h in pf_handles {
                        let _ = h.join();
                    }
                    return Err(format!("spawn lazy apfs prefetch: {e}"));
                }
            }
        }
        state.seed_initial_prefetch();
        let st = state.clone();
        let handle = match std::thread::Builder::new()
            .name("layerfs-apfs-http-acc".into())
            .spawn(move || accept_loop(listener, st))
        {
            Ok(h) => h,
            Err(e) => {
                state.reader.stop_prefetch();
                for h in pf_handles {
                    let _ = h.join();
                }
                return Err(format!("spawn lazy apfs http accept: {e}"));
            }
        };
        Ok(Self {
            addr,
            state,
            accept_thread: Mutex::new(Some(handle)),
            prefetch_threads: Mutex::new(pf_handles),
        })
    }

    /// URL passed to `DiskImages2` (`http://127.0.0.1:<port>/image.raw`).
    pub(crate) fn url(&self) -> String {
        format!("http://{}/image.raw", self.addr)
    }

    /// Stops accepting connections, shuts down any open client sockets, and
    /// joins every server thread cleanly.
    pub(crate) fn stop(&self) {
        if self.state.stop.swap(true, Ordering::AcqRel) {
            return;
        }
        self.state.reader.stop_prefetch();
        // Wake blocking `accept()`.
        let _ = TcpStream::connect(self.addr);
        if let Ok(mut guard) = self.accept_thread.lock() {
            if let Some(h) = guard.take() {
                let _ = h.join();
            }
        }
        if let Ok(mut socks) = self.state.sockets.lock() {
            for s in socks.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        let mut pending: Vec<JoinHandle<()>> = Vec::new();
        if let Ok(mut workers) = self.state.workers.lock() {
            for h in workers.drain(..) {
                if h.is_finished() {
                    let _ = h.join();
                } else {
                    pending.push(h);
                }
            }
        }
        if let Ok(mut guard) = self.prefetch_threads.lock() {
            for h in guard.drain(..) {
                if h.is_finished() {
                    let _ = h.join();
                } else {
                    pending.push(h);
                }
            }
        }
        if !pending.is_empty() {
            let cell = Arc::new(Mutex::new(Some(pending)));
            let cell_bg = Arc::clone(&cell);
            let spawned = std::thread::Builder::new()
                .name("layerfs-apfs-http-reap".into())
                .spawn(move || {
                    if let Ok(mut g) = cell_bg.lock() {
                        if let Some(handles) = g.take() {
                            for h in handles {
                                let _ = h.join();
                            }
                        }
                    }
                });
            if spawned.is_err() {
                if let Ok(mut g) = cell.lock() {
                    if let Some(handles) = g.take() {
                        for h in handles {
                            let _ = h.join();
                        }
                    }
                }
            }
        }
    }
}

impl Drop for LazyHttpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, state: Arc<SharedState>) {
    while !state.stop.load(Ordering::Acquire) {
        let Ok((stream, _)) = listener.accept() else {
            break;
        };
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let _ = stream.set_nodelay(true);
        if let Ok(cloned) = stream.try_clone() {
            if let Ok(mut socks) = state.sockets.lock() {
                socks.push(cloned);
            }
        }
        let st = state.clone();
        if let Ok(h) = std::thread::Builder::new()
            .name("layerfs-apfs-http-io".into())
            .spawn(move || serve_connection(stream, st))
        {
            if let Ok(mut workers) = state.workers.lock() {
                workers.retain(|w| !w.is_finished());
                workers.push(h);
            }
        }
    }
}

fn serve_connection(mut stream: TcpStream, state: Arc<SharedState>) {
    let mut req_buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut out_buf = Vec::new();
    let mut worker = WorkerIo::new();
    let total = state.backing.total_bytes;

    loop {
        let header_end = loop {
            if let Some(pos) = find_header_end(&req_buf) {
                break pos;
            }
            if req_buf.len() > 32 * 1024 || state.stop.load(Ordering::Acquire) {
                return;
            }
            match stream.read(&mut tmp) {
                Ok(0) | Err(_) => return,
                Ok(n) => req_buf.extend_from_slice(&tmp[..n]),
            }
        };

        let raw_hdr = &req_buf[..header_end];
        let (method_code, range_res, close_conn) = parse_request_headers(raw_hdr, total);
        req_buf.drain(..header_end + 4);

        let conn_hdr = if close_conn { "close" } else { "keep-alive" };
        let res = match method_code {
            1 => {
                let mut hdr = [0u8; 192];
                let mut cur = &mut hdr[..];
                let _ = write!(
                    cur,
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: {conn_hdr}\r\n\r\n"
                );
                let hlen = 192 - cur.len();
                stream.write_all(&hdr[..hlen])
            }
            2 => match range_res {
                Some(Ok((start, end_incl))) => {
                    let len = end_incl - start + 1;
                    let mut hdr = [0u8; 256];
                    let mut cur = &mut hdr[..];
                    let _ = write!(
                        cur,
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end_incl}/{total}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: {conn_hdr}\r\n\r\n"
                    );
                    let hlen = 256 - cur.len();
                    let hdr_bytes = &hdr[..hlen];
                    if let Some(direct) = state.try_direct_slice(start, len, &mut worker) {
                        match direct {
                            Ok(DirectSlice::One(win, s, e)) => {
                                write_all_triple(&mut stream, hdr_bytes, &win[s..e], &[])
                            }
                            Ok(DirectSlice::Two(w0, s0, w1, e1)) => {
                                write_all_triple(&mut stream, hdr_bytes, &w0[s0..], &w1[..e1])
                            }
                            Err(e) => Err(e),
                        }
                    } else if len <= STREAM_CHUNK as u64 {
                        let hdr_len = hdr_bytes.len();
                        let total_len = hdr_len + len as usize;
                        out_buf.resize(total_len, 0);
                        out_buf[..hdr_len].copy_from_slice(hdr_bytes);
                        match state.fill_range(
                            start,
                            &mut out_buf[hdr_len..total_len],
                            &mut worker,
                        ) {
                            Ok(()) => stream.write_all(&out_buf[..total_len]),
                            Err(e) => Err(e),
                        }
                    } else {
                        if stream.write_all(hdr_bytes).is_err() {
                            return;
                        }
                        stream_range(&mut stream, &state, start, len, &mut out_buf, &mut worker)
                    }
                }
                Some(Err(())) => write!(
                    stream,
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: {conn_hdr}\r\n\r\n"
                ),
                None => {
                    let hdr_res = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: {conn_hdr}\r\n\r\n"
                    );
                    if hdr_res.is_err() {
                        return;
                    }
                    stream_range(&mut stream, &state, 0, total, &mut out_buf, &mut worker)
                }
            },
            _ => write!(
                stream,
                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        };
        if res.is_err() || close_conn {
            return;
        }
    }
}

type ParsedHeaders = (u8, Option<Result<(u64, u64), ()>>, bool);

fn parse_request_headers(raw: &[u8], total: u64) -> ParsedHeaders {
    let Ok(header) = std::str::from_utf8(raw) else {
        return (0, None, true);
    };
    let mut lines = header.split("\r\n");
    let Some(req_line) = lines.next() else {
        return (0, None, true);
    };
    let method_code = if req_line.starts_with("GET ") {
        2
    } else if req_line.starts_with("HEAD ") {
        1
    } else {
        0
    };
    let mut range_res = None;
    let mut close_conn = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("range") {
                range_res = parse_range(v.trim(), total);
            } else if k.eq_ignore_ascii_case("connection") && v.trim().eq_ignore_ascii_case("close")
            {
                close_conn = true;
            }
        }
    }
    (method_code, range_res, close_conn)
}

fn write_all_triple(
    stream: &mut TcpStream,
    mut a: &[u8],
    mut b: &[u8],
    mut c: &[u8],
) -> io::Result<()> {
    while !a.is_empty() || !b.is_empty() || !c.is_empty() {
        let n = match (!a.is_empty(), !b.is_empty(), !c.is_empty()) {
            (true, true, true) => {
                stream.write_vectored(&[IoSlice::new(a), IoSlice::new(b), IoSlice::new(c)])?
            }
            (true, true, false) => stream.write_vectored(&[IoSlice::new(a), IoSlice::new(b)])?,
            (true, false, true) => stream.write_vectored(&[IoSlice::new(a), IoSlice::new(c)])?,
            (false, true, true) => stream.write_vectored(&[IoSlice::new(b), IoSlice::new(c)])?,
            (true, false, false) => stream.write(a)?,
            (false, true, false) => stream.write(b)?,
            (false, false, true) => stream.write(c)?,
            (false, false, false) => break,
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short vectored write",
            ));
        }
        let mut rem = n;
        let take_a = rem.min(a.len());
        a = &a[take_a..];
        rem -= take_a;
        let take_b = rem.min(b.len());
        b = &b[take_b..];
        rem -= take_b;
        let take_c = rem.min(c.len());
        c = &c[take_c..];
    }
    Ok(())
}

fn stream_range(
    stream: &mut TcpStream,
    state: &SharedState,
    mut pos: u64,
    mut rem: u64,
    buf: &mut Vec<u8>,
    worker: &mut WorkerIo,
) -> io::Result<()> {
    while rem > 0 {
        let chunk = (rem as usize).min(STREAM_CHUNK);
        if buf.len() != chunk {
            buf.resize(chunk, 0);
        }
        state.fill_range(pos, buf, worker)?;
        stream.write_all(buf)?;
        pos += chunk as u64;
        rem -= chunk as u64;
    }
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_range(hdr: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = hdr.strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (a, b) = first.split_once('-')?;
    if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        if suffix == 0 || total == 0 {
            return Some(Err(()));
        }
        let start = total.saturating_sub(suffix);
        return Some(Ok((start, total - 1)));
    }
    let start: u64 = a.parse().ok()?;
    if start >= total {
        return Some(Err(()));
    }
    let end = if b.is_empty() {
        total - 1
    } else {
        let parsed: u64 = b.parse().ok()?;
        if parsed < start {
            return Some(Err(()));
        }
        parsed.min(total - 1)
    };
    Some(Ok((start, end)))
}
