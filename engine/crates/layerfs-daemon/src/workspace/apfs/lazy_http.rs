//! Loopback HTTP/1.1 Keep-Alive Range server and bounded Store window cache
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
const MAX_CACHE_BYTES: usize = 128 * 1024 * 1024;
const MAX_VIEWS: usize = 16;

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

#[derive(Default)]
struct WindowCache {
    entries: HashMap<(ObjectId, u64), Arc<Vec<u8>>>,
    fifo: VecDeque<((ObjectId, u64), usize)>,
    bytes: usize,
    in_flight: HashSet<(ObjectId, u64)>,
}

struct LazyStoreReader {
    workspace: Arc<BoundWorkspace>,
    views: Mutex<VecDeque<(ObjectId, Arc<FileView>)>>,
    windows: (Mutex<WindowCache>, Condvar),
}

impl LazyStoreReader {
    fn new(workspace: Arc<BoundWorkspace>) -> Self {
        Self {
            workspace,
            views: Mutex::new(VecDeque::with_capacity(MAX_VIEWS)),
            windows: (Mutex::new(WindowCache::default()), Condvar::new()),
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
        let key = (root, win_idx);
        let (lock, cv) = &self.windows;
        {
            let mut guard = lock
                .lock()
                .map_err(|_| io::Error::other("cache poisoned"))?;
            loop {
                if let Some(data) = guard.entries.get(&key) {
                    return Ok(data.clone());
                }
                if guard.in_flight.insert(key) {
                    break;
                }
                guard = cv
                    .wait(guard)
                    .map_err(|_| io::Error::other("cache poisoned"))?;
            }
        }
        let fetched = self.fetch_window(root, file_size, win_idx, worker);
        if let Ok(mut guard) = lock.lock() {
            guard.in_flight.remove(&key);
            if let Ok(ref data) = fetched {
                if let std::collections::hash_map::Entry::Vacant(e) = guard.entries.entry(key) {
                    let sz = data.len().max(64);
                    e.insert(data.clone());
                    guard.fifo.push_back((key, sz));
                    guard.bytes = guard.bytes.saturating_add(sz);
                }
                while guard.bytes > MAX_CACHE_BYTES {
                    let Some((old_key, old_sz)) = guard.fifo.pop_front() else {
                        break;
                    };
                    guard.entries.remove(&old_key);
                    guard.bytes = guard.bytes.saturating_sub(old_sz);
                }
            }
            cv.notify_all();
        }
        fetched
    }

    fn fetch_window(
        &self,
        root: ObjectId,
        file_size: u64,
        win_idx: u64,
        worker: &mut WorkerIo,
    ) -> io::Result<Arc<Vec<u8>>> {
        let start = win_idx * WINDOW_BYTES;
        let end = (start + WINDOW_BYTES).min(file_size);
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
        if win_idx == 0 && file_size <= WINDOW_BYTES {
            let canonical = objects
                .read_canonical(root)
                .map_err(|e| io::Error::other(format!("lazy read root: {e}")))?;
            let view = FileView::from_canonical(root, canonical)
                .map_err(|e| io::Error::other(format!("lazy classify root: {e}")))?;
            if let Ok(Some(whole)) = view.whole_file_bytes() {
                return Ok(Arc::new(whole.to_vec()));
            }
            let mut buf = Vec::with_capacity((end - start) as usize);
            Timing::disabled("apfs.lazy.read", |scope| {
                view.read_range(objects, start..end, &mut buf, scope)
            })
            .0
            .map_err(|e| io::Error::other(format!("lazy read_range: {e}")))?;
            return Ok(Arc::new(buf));
        }
        let mut buf = Vec::with_capacity((end - start) as usize);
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
        let (start_blk, end_blk) = (start / bs, end.div_ceil(bs));

        let meta = &self.backing.meta_blocks;
        let mut m_idx = meta.partition_point(|&(b, _)| b < start_blk);
        while m_idx < meta.len() && meta[m_idx].0 < end_blk {
            let (blk, ref data) = meta[m_idx];
            self.tracker.mark_idx(m_idx);
            let blk_start = blk * bs;
            let (ov_start, ov_end) = (start.max(blk_start), end.min(blk_start + bs));
            if ov_start < ov_end {
                let n = (ov_end - ov_start) as usize;
                let (s, d) = ((ov_start - blk_start) as usize, (ov_start - start) as usize);
                dst[d..d + n].copy_from_slice(&data[s..s + n]);
            }
            m_idx += 1;
        }

        let extents = &self.backing.extents;
        let first_idx = extents.partition_point(|e| e.start_block + e.num_blocks <= start_blk);
        for ext in &extents[first_idx..] {
            if ext.start_block >= end_blk {
                break;
            }
            let ext_start = ext.start_block * bs;
            let valid = ext
                .file_size
                .saturating_sub(ext.file_offset)
                .min(ext.num_blocks * bs);
            let (ov_start, ov_end) = (start.max(ext_start), end.min(ext_start + valid));
            if ov_start < ov_end {
                let (d, n) = ((ov_start - start) as usize, (ov_end - ov_start) as usize);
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
        if let Ok(mut workers) = self.state.workers.lock() {
            for h in workers.drain(..) {
                let _ = h.join();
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
    let (mut req_buf, mut tmp, mut out_buf) = (Vec::with_capacity(4096), [0u8; 4096], Vec::new());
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
