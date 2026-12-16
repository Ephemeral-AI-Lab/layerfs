//! Loopback HTTP/1.1 Keep-Alive Range server and bounded Store reader caches
//! backing zero-materialization `DiskImages2` APFSX mounts.
use super::{
    oracle::LazyBlockTracker,
    synth::{LazyFileSource, LazyImageBacking},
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
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
};

const STREAM_CHUNK: usize = 4 * 1024 * 1024;
const WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const MAX_WINDOWS: usize = 16;
const MAX_VIEWS: usize = 16;
const SMALL_FILE_MAX: u64 = 256 * 1024;
const SMALL_CACHE_BYTES: usize = 64 * 1024 * 1024;
const SMALL_TILE_FILES: usize = 32;
const SMALL_TILE_BYTES: u64 = 256 * 1024;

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

    fn ensure_aux(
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

struct WindowCache {
    entries: VecDeque<((ObjectId, u64), Arc<Vec<u8>>)>,
    in_flight: HashSet<(ObjectId, u64)>,
}

struct SmallCache {
    map: HashMap<ObjectId, Arc<[u8]>>,
    fifo: VecDeque<(ObjectId, usize)>,
    bytes: usize,
}

struct LazyStoreReader {
    workspace: Arc<BoundWorkspace>,
    views: Mutex<VecDeque<(ObjectId, Arc<FileView>)>>,
    windows: (Mutex<WindowCache>, Condvar),
    small: Mutex<SmallCache>,
}

impl LazyStoreReader {
    fn new(workspace: Arc<BoundWorkspace>) -> Self {
        Self {
            workspace,
            views: Mutex::new(VecDeque::with_capacity(MAX_VIEWS)),
            windows: (
                Mutex::new(WindowCache {
                    entries: VecDeque::with_capacity(MAX_WINDOWS),
                    in_flight: HashSet::new(),
                }),
                Condvar::new(),
            ),
            small: Mutex::new(SmallCache {
                map: HashMap::with_capacity(1024),
                fifo: VecDeque::with_capacity(1024),
                bytes: 0,
            }),
        }
    }

    fn load_small_objects(
        &self,
        ids: &[ObjectId],
        worker: &mut WorkerIo,
    ) -> io::Result<Vec<(ObjectId, Arc<[u8]>)>> {
        let op_fallback;
        let (aux_opt, _) = worker.ensure_aux(&self.workspace);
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

    fn ensure_small_range(
        &self,
        backing: &LazyImageBacking,
        first_idx: usize,
        end_idx: usize,
        worker: &mut WorkerIo,
    ) -> io::Result<()> {
        let extents = &backing.extents;
        let mut to_fetch = Vec::new();
        {
            let guard = self
                .small
                .lock()
                .map_err(|_| io::Error::other("small cache poisoned"))?;
            let mut missing_req = false;
            for ext in &extents[first_idx..end_idx] {
                if ext.file_size <= SMALL_FILE_MAX {
                    let LazyFileSource::StoreRoot(root) = ext.source;
                    if !guard.map.contains_key(&root) {
                        missing_req = true;
                        to_fetch.push(root);
                    }
                }
            }
            if !missing_req {
                return Ok(());
            }
            if end_idx - first_idx < SMALL_TILE_FILES {
                let tile_hi = (first_idx + SMALL_TILE_FILES).min(extents.len());
                let mut tile_bytes = 0u64;
                for ext in &extents[end_idx..tile_hi] {
                    if ext.file_size > SMALL_FILE_MAX
                        || tile_bytes.saturating_add(ext.file_size) > SMALL_TILE_BYTES
                    {
                        continue;
                    }
                    let LazyFileSource::StoreRoot(root) = ext.source;
                    if !guard.map.contains_key(&root) {
                        tile_bytes = tile_bytes.saturating_add(ext.file_size);
                        to_fetch.push(root);
                    }
                }
            }
        }
        to_fetch.sort_unstable();
        to_fetch.dedup();
        if to_fetch.is_empty() {
            return Ok(());
        }
        let fetched = self.load_small_objects(&to_fetch, worker)?;
        let mut guard = self
            .small
            .lock()
            .map_err(|_| io::Error::other("small cache poisoned"))?;
        for (id, bytes) in fetched {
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
        Ok(())
    }

    fn get_small(&self, root: ObjectId, worker: &mut WorkerIo) -> io::Result<Arc<[u8]>> {
        if let Ok(guard) = self.small.lock() {
            if let Some(bytes) = guard.map.get(&root) {
                return Ok(bytes.clone());
            }
        }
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

    fn read_window(
        &self,
        root: ObjectId,
        file_size: u64,
        win_idx: u64,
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
                    return Ok(data);
                }
                if guard.in_flight.insert(key) {
                    break;
                }
                guard = cv
                    .wait(guard)
                    .map_err(|_| io::Error::other("cache poisoned"))?;
            }
        }
        let fetched = (|| -> io::Result<Arc<Vec<u8>>> {
            let start = win_idx * WINDOW_BYTES;
            let end = (start + WINDOW_BYTES).min(file_size);
            let mut buf = Vec::with_capacity((end - start) as usize);
            let op_fallback;
            let (aux_opt, pages) = worker.ensure_aux(&self.workspace);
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
        if file_size <= SMALL_FILE_MAX {
            let bytes = self.get_small(root, worker)?;
            let start = usize::try_from(file_off)
                .unwrap_or(bytes.len())
                .min(bytes.len());
            let take = (bytes.len() - start).min(dst.len());
            dst[..take].copy_from_slice(&bytes[start..start + take]);
            dst[take..].fill(0);
            return Ok(());
        }
        let mut written = 0usize;
        while written < dst.len() {
            let win = self.read_window(root, file_size, file_off / WINDOW_BYTES, worker)?;
            let win_off = (file_off % WINDOW_BYTES) as usize;
            let take = win.len().saturating_sub(win_off).min(dst.len() - written);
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
    tracker: Arc<LazyBlockTracker>,
    reader: LazyStoreReader,
    stop: AtomicBool,
    sockets: Mutex<Vec<TcpStream>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl SharedState {
    fn fill_range(&self, start: u64, dst: &mut [u8], worker: &mut WorkerIo) -> io::Result<()> {
        dst.fill(0);
        if dst.is_empty() {
            return Ok(());
        }
        let bs = BLK_SIZE as u64;
        let end = start.saturating_add(dst.len() as u64);
        let start_blk = start / bs;
        let end_blk = end.div_ceil(bs);

        let meta = &self.backing.meta_blocks;
        let mut m_idx = meta.partition_point(|&(b, _)| b < start_blk);
        while m_idx < meta.len() && meta[m_idx].0 < end_blk {
            let (blk, ref data) = meta[m_idx];
            self.tracker.mark_idx(m_idx);
            let blk_start = blk * bs;
            let ov_start = start.max(blk_start);
            let ov_end = end.min(blk_start + bs);
            if ov_start < ov_end {
                let n = (ov_end - ov_start) as usize;
                let s = (ov_start - blk_start) as usize;
                let d = (ov_start - start) as usize;
                dst[d..d + n].copy_from_slice(&data[s..s + n]);
            }
            m_idx += 1;
        }

        let extents = &self.backing.extents;
        let first_idx = extents.partition_point(|e| e.start_block + e.num_blocks <= start_blk);
        let mut end_idx = first_idx;
        let mut has_small = false;
        while end_idx < extents.len() && extents[end_idx].start_block < end_blk {
            has_small |= extents[end_idx].file_size <= SMALL_FILE_MAX;
            end_idx += 1;
        }
        if has_small {
            self.reader
                .ensure_small_range(&self.backing, first_idx, end_idx, worker)?;
        }
        for ext in &extents[first_idx..end_idx] {
            let ext_start = ext.start_block * bs;
            let valid = ext
                .file_size
                .saturating_sub(ext.file_offset)
                .min(ext.num_blocks * bs);
            let ov_start = start.max(ext_start);
            let ov_end = end.min(ext_start + valid);
            if ov_start < ov_end {
                let d = (ov_start - start) as usize;
                let n = (ov_end - ov_start) as usize;
                let LazyFileSource::StoreRoot(root) = ext.source;
                self.reader.copy_file_range(
                    root,
                    ext.file_size,
                    ext.file_offset + (ov_start - ext_start),
                    &mut dst[d..d + n],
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
}

impl LazyHttpServer {
    pub(crate) fn start(
        backing: Arc<LazyImageBacking>,
        workspace: Arc<BoundWorkspace>,
    ) -> Result<(Self, Arc<LazyBlockTracker>), String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("bind lazy apfs http server: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("lazy apfs http addr: {e}"))?;
        let tracker = Arc::new(LazyBlockTracker::new(backing.meta_blocks.len()));
        let state = Arc::new(SharedState {
            backing,
            tracker: tracker.clone(),
            reader: LazyStoreReader::new(workspace),
            stop: AtomicBool::new(false),
            sockets: Mutex::new(Vec::new()),
            workers: Mutex::new(Vec::new()),
        });
        let st = state.clone();
        let handle = std::thread::Builder::new()
            .name("layerfs-apfs-http-acc".into())
            .spawn(move || accept_loop(listener, st))
            .map_err(|e| format!("spawn lazy apfs http accept: {e}"))?;
        Ok((
            Self {
                addr,
                state,
                accept_thread: Mutex::new(Some(handle)),
            },
            tracker,
        ))
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}/image.raw", self.addr)
    }

    pub(crate) fn stop(&self) {
        if self.state.stop.swap(true, Ordering::AcqRel) {
            return;
        }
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
        let mut pending = Vec::new();
        if let Ok(mut workers) = self.state.workers.lock() {
            for h in workers.drain(..) {
                if h.is_finished() {
                    let _ = h.join();
                } else {
                    pending.push(h);
                }
            }
        }
        if !pending.is_empty() {
            let _ = std::thread::Builder::new()
                .name("layerfs-apfs-http-reap".into())
                .spawn(move || {
                    for h in pending {
                        let _ = h.join();
                    }
                });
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
            if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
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
        let (method, range_res, close_conn) = parse_request_headers(&req_buf[..header_end], total);
        req_buf.drain(..header_end + 4);
        let conn = if close_conn { "close" } else { "keep-alive" };

        let res = match method {
            1 => write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: {conn}\r\n\r\n"
            ),
            2 => match range_res {
                Some(Ok((start, end_incl))) => {
                    let len = end_incl - start + 1;
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end_incl}/{total}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: {conn}\r\n\r\n"
                    );
                    send_range(&mut stream, &state, hdr.as_bytes(), start, len, &mut out_buf, &mut worker)
                }
                Some(Err(())) => write!(
                    stream,
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: {conn}\r\n\r\n"
                ),
                None => {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: {conn}\r\n\r\n"
                    );
                    send_range(&mut stream, &state, hdr.as_bytes(), 0, total, &mut out_buf, &mut worker)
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

fn send_range(
    stream: &mut TcpStream,
    state: &SharedState,
    hdr: &[u8],
    mut pos: u64,
    mut rem: u64,
    buf: &mut Vec<u8>,
    worker: &mut WorkerIo,
) -> io::Result<()> {
    if rem <= STREAM_CHUNK as u64 {
        let total_len = hdr.len() + rem as usize;
        buf.resize(total_len, 0);
        buf[..hdr.len()].copy_from_slice(hdr);
        state.fill_range(pos, &mut buf[hdr.len()..total_len], worker)?;
        return stream.write_all(&buf[..total_len]);
    }
    stream.write_all(hdr)?;
    while rem > 0 {
        let chunk = (rem as usize).min(STREAM_CHUNK);
        buf.resize(chunk, 0);
        state.fill_range(pos, buf, worker)?;
        stream.write_all(buf)?;
        pos += chunk as u64;
        rem -= chunk as u64;
    }
    Ok(())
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
    let method = if req_line.starts_with("GET ") {
        2
    } else if req_line.starts_with("HEAD ") {
        1
    } else {
        0
    };
    let (mut range_res, mut close_conn) = (None, false);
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
    (method, range_res, close_conn)
}

fn parse_range(hdr: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let first = hdr.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = first.split_once('-')?;
    if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        return Some(if suffix == 0 || total == 0 {
            Err(())
        } else {
            Ok((total.saturating_sub(suffix), total - 1))
        });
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
