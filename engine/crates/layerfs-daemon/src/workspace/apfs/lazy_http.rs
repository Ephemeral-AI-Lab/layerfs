//! Multithreaded loopback HTTP/1.1 Keep-Alive Range server backing
//! zero-materialization `DiskImages2` APFSX mounts.
//!
//! Features:
//! - Overlapped startup (`start_pending` + `publish_backing`): answers `HEAD`
//!   immediately while `synthesize_root` finishes in parallel with
//!   `diskimagesiod` XPC launch.
//! - Zero-copy vectored metadata block serving from sorted `meta_blocks` with
//!   lock-free `LazyBlockTracker` recording for O(touched dirs) commits.
//! - Batched small-file extent cache + disk-order wave prefetching and 8 MiB
//!   single-flight large-file windows via [`LazyStoreReader`].
use super::{
    lazy_cache::{LazyStoreReader, PrefetchJob, WorkerIo, SMALL_FILE_MAX, WINDOW_BYTES},
    oracle::LazyBlockTracker,
    synth::{LazyFileSource, LazyImageBacking},
    synth_btree::BLK_SIZE,
};
use crate::store::BoundWorkspace;
use std::{
    io::{self, IoSlice, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    thread::JoinHandle,
};

const STREAM_CHUNK: usize = 4 * 1024 * 1024;
const INITIAL_PREFETCH_WINDOWS: usize = 4;
const DIRECT_META_MAX_BLKS: usize = 32;

type ReadyBacking = (Arc<LazyImageBacking>, Arc<LazyBlockTracker>);

enum BackingGate {
    Pending,
    Ready,
    Failed,
}

struct SharedState {
    total_bytes: u64,
    ready_fast: OnceLock<ReadyBacking>,
    gate: (Mutex<BackingGate>, Condvar),
    reader: LazyStoreReader,
    stop: AtomicBool,
    sockets: Mutex<Vec<TcpStream>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

enum DirectSlice {
    Small(Arc<[u8]>, usize, usize),
    One(Arc<Vec<u8>>, usize, usize),
    Two(Arc<Vec<u8>>, usize, Arc<Vec<u8>>, usize),
}

impl SharedState {
    fn wait_ready(&self) -> Option<&ReadyBacking> {
        if let Some(r) = self.ready_fast.get() {
            return Some(r);
        }
        let (lock, cv) = &self.gate;
        let mut guard = lock.lock().ok()?;
        loop {
            match &*guard {
                BackingGate::Ready => {
                    drop(guard);
                    return self.ready_fast.get();
                }
                BackingGate::Failed => return None,
                BackingGate::Pending => {
                    if self.stop.load(Ordering::Acquire) {
                        return None;
                    }
                    guard = cv.wait(guard).ok()?;
                }
            }
        }
    }

    fn seed_initial_prefetch(&self, backing: &LazyImageBacking) {
        let mut jobs: Vec<PrefetchJob> = Vec::with_capacity(INITIAL_PREFETCH_WINDOWS);
        for ext in &backing.extents {
            if jobs.len() >= INITIAL_PREFETCH_WINDOWS {
                break;
            }
            if ext.file_size <= SMALL_FILE_MAX {
                // Do not pre-read tiny files on mount: T4/T3/T6 may never read
                // any payloads; small-file lookahead starts on first data read.
                continue;
            }
            let LazyFileSource::StoreRoot(root) = ext.source;
            let start_win = ext.file_offset / WINDOW_BYTES;
            let end_byte = ext
                .file_offset
                .saturating_add(ext.num_blocks * (BLK_SIZE as u64))
                .min(ext.file_size);
            let end_win = end_byte.div_ceil(WINDOW_BYTES);
            for w in start_win..end_win {
                let job = PrefetchJob::LargeWindow(root, ext.file_size, w);
                if !jobs.contains(&job) {
                    jobs.push(job);
                    if jobs.len() >= INITIAL_PREFETCH_WINDOWS {
                        break;
                    }
                }
            }
        }
        self.reader.push_prefetch_jobs(jobs);
    }

    /// Zero-copy fast path when `[start..start+len)` is a block-aligned
    /// contiguous run of synthesized metadata blocks (almost every `apfs.kext`
    /// B-tree read). Marks every served block in `tracker` before sending.
    fn try_write_direct_meta(
        &self,
        stream: &mut TcpStream,
        hdr_bytes: &[u8],
        backing: &LazyImageBacking,
        tracker: &LazyBlockTracker,
        start: u64,
        len: u64,
    ) -> Option<io::Result<()>> {
        let bs = BLK_SIZE as u64;
        if len == 0 || start % bs != 0 || len % bs != 0 {
            return None;
        }
        let nblks = (len / bs) as usize;
        if nblks == 0 || nblks > DIRECT_META_MAX_BLKS {
            return None;
        }
        let start_blk = start / bs;
        let meta = &backing.meta_blocks;
        let idx = meta.partition_point(|&(b, _)| b < start_blk);
        if idx + nblks > meta.len() {
            return None;
        }
        for i in 0..nblks {
            if meta[idx + i].0 != start_blk + (i as u64) {
                return None;
            }
        }
        tracker.mark_range(idx, idx + nblks);
        let mut slices: Vec<&[u8]> = Vec::with_capacity(nblks + 1);
        slices.push(hdr_bytes);
        for item in &meta[idx..idx + nblks] {
            slices.push(&item.1);
        }
        Some(write_all_slices(stream, &slices))
    }

    /// Zero-copy fast path when `[start..start+len]` lies entirely inside one
    /// file extent (not overlapping any metadata block).
    fn try_direct_slice(
        &self,
        backing: &LazyImageBacking,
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
        let meta = &backing.meta_blocks;
        let m_idx = meta.partition_point(|&(b, _)| b < start_blk);
        if meta.get(m_idx).is_some_and(|&(b, _)| b < end_blk) {
            return None;
        }
        let extents = &backing.extents;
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
        if ext.file_size <= SMALL_FILE_MAX {
            self.reader.schedule_small_prefetch(backing, idx + 1);
            if let Err(e) = self
                .reader
                .ensure_small_range(backing, idx, idx + 1, worker)
            {
                return Some(Err(e));
            }
            return match self.reader.get_small(*root, worker) {
                Ok(bytes) => {
                    let s = file_off as usize;
                    let e = s + len as usize;
                    if e <= bytes.len() {
                        Some(Ok(DirectSlice::Small(bytes, s, e)))
                    } else {
                        None
                    }
                }
                Err(e) => Some(Err(e)),
            };
        }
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
    fn fill_range(
        &self,
        backing: &LazyImageBacking,
        tracker: &LazyBlockTracker,
        start: u64,
        dst: &mut [u8],
        worker: &mut WorkerIo,
    ) -> io::Result<()> {
        dst.fill(0);
        let len = dst.len() as u64;
        if len == 0 {
            return Ok(());
        }
        let end = start.saturating_add(len);
        let start_blk = start / (BLK_SIZE as u64);
        let end_blk = end.div_ceil(BLK_SIZE as u64);

        // 1. Copy any overlapping synthesized/template metadata blocks and mark
        //    every touched block in `tracker` before replying.
        let meta = &backing.meta_blocks;
        let mut m_idx = meta.partition_point(|&(b, _)| b < start_blk);
        while m_idx < meta.len() {
            let (blk, ref data) = meta[m_idx];
            if blk >= end_blk {
                break;
            }
            tracker.mark_idx(m_idx);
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
            m_idx += 1;
        }

        // 2. Batch-fetch any overlapping small files in ONE SQLite call, then
        //    copy all overlapping file data extents and schedule lookahead.
        let extents = &backing.extents;
        if extents.is_empty() {
            return Ok(());
        }
        let first_idx = extents.partition_point(|e| e.start_block + e.num_blocks <= start_blk);
        let mut end_idx = first_idx;
        let mut has_small = false;
        while end_idx < extents.len() {
            let ext = &extents[end_idx];
            if ext.start_block >= end_blk {
                break;
            }
            if ext.file_size <= SMALL_FILE_MAX {
                has_small = true;
            }
            end_idx += 1;
        }
        if has_small {
            self.reader.schedule_small_prefetch(backing, end_idx);
            self.reader
                .ensure_small_range(backing, first_idx, end_idx, worker)?;
        }

        for ext in &extents[first_idx..end_idx] {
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
    /// Starts the server with known `total_bytes` before `synthesize_root`
    /// finishes so `HEAD /image.raw` and `diskimagesiod` launch overlap with
    /// B-tree synthesis. Call [`Self::publish_backing`] or [`Self::fail_pending`].
    pub(crate) fn start_pending(
        total_bytes: u64,
        workspace: Arc<BoundWorkspace>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("bind lazy apfs http server: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("lazy apfs http addr: {e}"))?;
        let state = Arc::new(SharedState {
            total_bytes,
            ready_fast: OnceLock::new(),
            gate: (Mutex::new(BackingGate::Pending), Condvar::new()),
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

    /// Publishes the completed `LazyImageBacking`, unblocking any waiting `GET`
    /// requests and returning the bound [`LazyBlockTracker`].
    pub(crate) fn publish_backing(&self, backing: Arc<LazyImageBacking>) -> Arc<LazyBlockTracker> {
        let tracker = Arc::new(LazyBlockTracker::new(backing.meta_blocks.len()));
        self.state.seed_initial_prefetch(&backing);
        let _ = self.state.ready_fast.set((backing, tracker.clone()));
        if let Ok(mut g) = self.state.gate.0.lock() {
            *g = BackingGate::Ready;
            self.state.gate.1.notify_all();
        }
        tracker
    }

    /// Signals synthesis failure/fallback so any waiting `GET` fails promptly.
    pub(crate) fn fail_pending(&self) {
        if let Ok(mut g) = self.state.gate.0.lock() {
            if matches!(*g, BackingGate::Pending) {
                *g = BackingGate::Failed;
            }
            self.state.gate.1.notify_all();
        }
    }

    /// Starts the server with an already-built `backing` and returns both the
    /// server and its bound [`LazyBlockTracker`].
    pub(crate) fn start(
        backing: Arc<LazyImageBacking>,
        workspace: Arc<BoundWorkspace>,
    ) -> Result<(Self, Arc<LazyBlockTracker>), String> {
        let srv = Self::start_pending(backing.total_bytes, workspace)?;
        let tracker = srv.publish_backing(backing);
        Ok((srv, tracker))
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
        self.fail_pending();
        self.state.reader.stop_prefetch();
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
    let total = state.total_bytes;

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
            2 => {
                let Some((backing, tracker)) = state.wait_ready() else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                };
                match range_res {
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
                        if let Some(meta_res) = state.try_write_direct_meta(
                            &mut stream,
                            hdr_bytes,
                            backing,
                            tracker,
                            start,
                            len,
                        ) {
                            meta_res
                        } else if let Some(direct) =
                            state.try_direct_slice(backing, start, len, &mut worker)
                        {
                            match direct {
                                Ok(DirectSlice::Small(bytes, s, e)) => {
                                    write_all_slices(&mut stream, &[hdr_bytes, &bytes[s..e]])
                                }
                                Ok(DirectSlice::One(win, s, e)) => {
                                    write_all_slices(&mut stream, &[hdr_bytes, &win[s..e]])
                                }
                                Ok(DirectSlice::Two(w0, s0, w1, e1)) => {
                                    write_all_slices(&mut stream, &[hdr_bytes, &w0[s0..], &w1[..e1]])
                                }
                                Err(e) => Err(e),
                            }
                        } else if len <= STREAM_CHUNK as u64 {
                            let hdr_len = hdr_bytes.len();
                            let total_len = hdr_len + len as usize;
                            out_buf.resize(total_len, 0);
                            out_buf[..hdr_len].copy_from_slice(hdr_bytes);
                            match state.fill_range(
                                backing,
                                tracker,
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
                            stream_range(
                                &mut stream,
                                &state,
                                backing,
                                tracker,
                                start,
                                len,
                                &mut out_buf,
                                &mut worker,
                            )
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
                        stream_range(
                            &mut stream,
                            &state,
                            backing,
                            tracker,
                            0,
                            total,
                            &mut out_buf,
                            &mut worker,
                        )
                    }
                }
            }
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

fn write_all_slices(stream: &mut TcpStream, parts: &[&[u8]]) -> io::Result<()> {
    let mut idx = 0usize;
    let mut off = 0usize;
    while idx < parts.len() {
        while idx < parts.len() && off >= parts[idx].len() {
            idx += 1;
            off = 0;
        }
        if idx >= parts.len() {
            break;
        }
        let mut iov: Vec<IoSlice<'_>> = Vec::with_capacity(parts.len() - idx);
        iov.push(IoSlice::new(&parts[idx][off..]));
        for p in &parts[idx + 1..] {
            if !p.is_empty() {
                iov.push(IoSlice::new(p));
            }
        }
        let n = stream.write_vectored(&iov)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short vectored write",
            ));
        }
        let mut rem = n;
        while rem > 0 && idx < parts.len() {
            let avail = parts[idx].len() - off;
            if rem < avail {
                off += rem;
                rem = 0;
            } else {
                rem -= avail;
                idx += 1;
                off = 0;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_range(
    stream: &mut TcpStream,
    state: &SharedState,
    backing: &LazyImageBacking,
    tracker: &LazyBlockTracker,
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
        state.fill_range(backing, tracker, pos, buf, worker)?;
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
