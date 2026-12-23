//! Public RPC behavior tests for `layerfs_nfs::Server`'s `WorkerPool` dispatch
//! narrowing, per-connection `MAX_INFLIGHT` backpressure, write-error shutdown,
//! `READDIR`/`READDIRPLUS` pipeline boundary, and concurrent startup/shutdown.
//!
//! Uses only public `layerfs_nfs`, `layerfs_vfs::ports::mount`, and existing
//! test-support helpers (`client`, `rig`, `spy`). No production hooks or
//! private fields are accessed.
#[allow(dead_code)]
#[path = "support/client.rs"]
mod client;
#[allow(dead_code)]
#[path = "support/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "support/spy.rs"]
mod spy;

use layerfs_nfs::protocol::{
    rpc::{write_record, Records},
    xdr::{Reader, Writer},
};
use layerfs_overlay::{
    KernelCookieOffer, KernelDirectoryAttribute, KernelDirectoryAttributeCandidate,
    KernelDirectoryAttributeScope, KernelMount, Publication,
};
use layerfs_vfs::{
    ports::mount::{
        Fence, MountServices, RequestServices, ServiceError, ServiceFuture, ServiceReply,
    },
    BaseView, KernelDirectoryWindow, KernelMutationOutcome, KernelReadOperation, KernelReadOutcome,
    KernelVisitRequest, KernelWindow, VisitFacts, WriteData,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Barrier, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const UID: u32 = 501;
const GID: u32 = 20;
const NFS: u32 = client::NFS;
const MOUNT: u32 = client::MOUNT;
const OK: u32 = client::OK;
const STALE: u32 = client::STALE;
const BADHANDLE: u32 = 10001;
const ACCEPT_GARBAGE_ARGS: u32 = 4;
const ACCEPT_SYSTEM_ERR: u32 = 5;
const MAX_INFLIGHT: usize = 32;
const DEADLINE: Duration = Duration::from_secs(5);
const INLINE_WAIT: Duration = Duration::from_secs(3);
const HOLD_CHECK: Duration = Duration::from_millis(150);

fn pool_size() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 8)
}

fn pattern_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push((state >> 32) as u8);
    }
    out
}

/// Closes a TCP socket with `SO_LINGER(0)` so the kernel sends an immediate
/// RST on loopback and subsequent peer writes fail deterministically.
fn reset_close(stream: TcpStream) {
    use std::os::unix::io::AsRawFd;
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&linger as *const libc::linger).cast(),
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        );
    }
    drop(stream);
}

fn encode_call(xid: u32, program: u32, procedure: u32, args: &[u8]) -> Vec<u8> {
    let mut cred = Writer::new();
    cred.u32(0).opaque(b"test").u32(UID).u32(GID).u32(0);
    let mut call = Writer::new();
    call.u32(xid)
        .u32(0)
        .u32(2)
        .u32(program)
        .u32(3)
        .u32(procedure);
    call.u32(1).opaque(cred.as_bytes());
    call.u32(0).u32(0);
    call.fixed(args);
    call.into_bytes()
}

fn frame_record(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&((body.len() as u32) | (1 << 31)).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn encode_null(xid: u32) -> Vec<u8> {
    encode_call(xid, NFS, 0, &[])
}

fn encode_getattr(xid: u32, handle: &[u8]) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(handle);
    encode_call(xid, NFS, 1, args.as_bytes())
}

fn encode_lookup(xid: u32, dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(dir).opaque(name);
    encode_call(xid, NFS, 3, args.as_bytes())
}

fn encode_access(xid: u32, handle: &[u8], mask: u32) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(handle).u32(mask);
    encode_call(xid, NFS, 4, args.as_bytes())
}

fn encode_readlink(xid: u32, handle: &[u8]) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(handle);
    encode_call(xid, NFS, 5, args.as_bytes())
}

fn encode_read(xid: u32, handle: &[u8], offset: u64, count: u32) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(handle).u64(offset).u32(count);
    encode_call(xid, NFS, 6, args.as_bytes())
}

fn encode_write(xid: u32, handle: &[u8], offset: u64, data: &[u8]) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(handle)
        .u64(offset)
        .u32(data.len() as u32)
        .u32(0)
        .opaque(data);
    encode_call(xid, NFS, 7, args.as_bytes())
}

fn encode_remove(xid: u32, dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(dir).opaque(name);
    encode_call(xid, NFS, 12, args.as_bytes())
}

fn encode_readdir(
    xid: u32,
    dir: &[u8],
    cookie: u64,
    verifier: u64,
    budget: u32,
    plus: bool,
) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(dir).u64(cookie).u64(verifier).u32(budget);
    if plus {
        args.u32(budget);
    }
    encode_call(xid, NFS, if plus { 17 } else { 16 }, args.as_bytes())
}

fn encode_fsstat(xid: u32, handle: &[u8]) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(handle);
    encode_call(xid, NFS, 18, args.as_bytes())
}

fn encode_fsinfo(xid: u32, handle: &[u8]) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(handle);
    encode_call(xid, NFS, 19, args.as_bytes())
}

fn encode_pathconf(xid: u32, handle: &[u8]) -> Vec<u8> {
    let mut args = Writer::new();
    args.opaque(handle);
    encode_call(xid, NFS, 20, args.as_bytes())
}

#[derive(Debug)]
struct Reply {
    xid: u32,
    accept: u32,
    body: Vec<u8>,
}

impl Reply {
    fn nfs_status(&self) -> (u32, &[u8]) {
        assert_eq!(
            self.accept, 0,
            "xid {} RPC accept status {}",
            self.xid, self.accept
        );
        let mut r = Reader::new(&self.body);
        let status = r.u32().unwrap();
        let rest = &self.body[self.body.len() - r.remaining()..];
        (status, rest)
    }

    fn decode_read(&self) -> Result<(Vec<u8>, bool), u32> {
        let (status, rest) = self.nfs_status();
        if status != OK {
            return Err(status);
        }
        let mut r = Reader::new(rest);
        skip_post_op(&mut r);
        let count = r.u32().unwrap();
        let eof = r.bool().unwrap();
        let data = r.opaque(1 << 20).unwrap().to_vec();
        assert_eq!(count as usize, data.len());
        Ok((data, eof))
    }

    fn decode_write_count(&self) -> Result<u32, u32> {
        let (status, rest) = self.nfs_status();
        if status != OK {
            return Err(status);
        }
        let mut r = Reader::new(rest);
        skip_wcc(&mut r);
        Ok(r.u32().unwrap())
    }

    fn decode_getattr_size(&self) -> Result<u64, u32> {
        let (status, rest) = self.nfs_status();
        if status != OK {
            return Err(status);
        }
        let mut r = Reader::new(rest);
        let _kind = r.u32().unwrap();
        let _mode = r.u32().unwrap();
        let _nlink = r.u32().unwrap();
        let _uid = r.u32().unwrap();
        let _gid = r.u32().unwrap();
        Ok(r.u64().unwrap())
    }

    fn decode_lookup_handle(&self) -> Result<Vec<u8>, u32> {
        let (status, rest) = self.nfs_status();
        if status != OK {
            return Err(status);
        }
        let mut r = Reader::new(rest);
        Ok(r.opaque(64).unwrap().to_vec())
    }

    fn decode_access(&self) -> Result<u32, u32> {
        let (status, rest) = self.nfs_status();
        if status != OK {
            return Err(status);
        }
        let mut r = Reader::new(rest);
        skip_post_op(&mut r);
        Ok(r.u32().unwrap())
    }

    fn decode_readlink(&self) -> Result<Vec<u8>, u32> {
        let (status, rest) = self.nfs_status();
        if status != OK {
            return Err(status);
        }
        let mut r = Reader::new(rest);
        skip_post_op(&mut r);
        Ok(r.opaque(4096).unwrap().to_vec())
    }

    fn decode_readdir_names(&self, plus: bool) -> Result<Vec<Vec<u8>>, u32> {
        let (status, rest) = self.nfs_status();
        if status != OK {
            return Err(status);
        }
        let mut r = Reader::new(rest);
        skip_post_op(&mut r);
        let _verifier = r.u64().unwrap();
        let mut names = Vec::new();
        while r.bool().unwrap() {
            let _fileid = r.u64().unwrap();
            let name = r.opaque(4096).unwrap().to_vec();
            let _cookie = r.u64().unwrap();
            if plus {
                skip_post_op(&mut r);
                if r.bool().unwrap() {
                    let _handle = r.opaque(64).unwrap();
                }
            }
            names.push(name);
        }
        let _eof = r.bool().unwrap();
        Ok(names)
    }
}

fn skip_fattr(r: &mut Reader<'_>) {
    let _kind = r.u32().unwrap();
    let _mode = r.u32().unwrap();
    let _nlink = r.u32().unwrap();
    let _uid = r.u32().unwrap();
    let _gid = r.u32().unwrap();
    let _size = r.u64().unwrap();
    let _used = r.u64().unwrap();
    let _rdev = (r.u32().unwrap(), r.u32().unwrap());
    let _fsid = r.u64().unwrap();
    let _fileid = r.u64().unwrap();
    let _atime = (r.u32().unwrap(), r.u32().unwrap());
    let _mtime = (r.u32().unwrap(), r.u32().unwrap());
    let _ctime = (r.u32().unwrap(), r.u32().unwrap());
}

fn skip_post_op(r: &mut Reader<'_>) {
    if r.bool().unwrap() {
        skip_fattr(r);
    }
}

fn skip_wcc(r: &mut Reader<'_>) {
    if r.bool().unwrap() {
        let _size = r.u64().unwrap();
        let _mtime = (r.u32().unwrap(), r.u32().unwrap());
        let _ctime = (r.u32().unwrap(), r.u32().unwrap());
    }
    skip_post_op(r);
}

struct RawClient {
    stream: TcpStream,
    records: Records,
}

impl RawClient {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        Self {
            stream,
            records: Records::new(),
        }
    }

    fn set_read_timeout(&self, timeout: Duration) {
        self.stream.set_read_timeout(Some(timeout)).unwrap();
    }

    fn send(&mut self, call: &[u8]) {
        write_record(&mut self.stream, call).unwrap();
    }

    fn send_batch(&mut self, calls: &[Vec<u8>]) {
        use std::io::Write;
        let mut buf = Vec::new();
        for call in calls {
            buf.extend_from_slice(&frame_record(call));
        }
        self.stream.write_all(&buf).unwrap();
    }

    fn recv(&mut self) -> Reply {
        let record = self
            .records
            .read(&mut self.stream)
            .expect("read reply record")
            .expect("unexpected EOF reading reply");
        let mut r = Reader::new(&record);
        let xid = r.u32().unwrap();
        assert_eq!(r.u32().unwrap(), 1, "expected RPC reply for xid {xid}");
        assert_eq!(r.u32().unwrap(), 0, "expected accepted reply for xid {xid}");
        let _flavor = r.u32().unwrap();
        let _verifier = r.opaque(400).unwrap();
        let accept = r.u32().unwrap();
        let body = record[record.len() - r.remaining()..].to_vec();
        Reply { xid, accept, body }
    }

    fn mnt(&mut self, xid: u32, path: &str) -> Vec<u8> {
        let mut args = Writer::new();
        args.opaque(path.as_bytes());
        self.send(&encode_call(xid, MOUNT, 1, args.as_bytes()));
        let reply = self.recv();
        assert_eq!(reply.xid, xid);
        let (status, rest) = reply.nfs_status();
        assert_eq!(status, 0, "MNT3_OK");
        Reader::new(rest).opaque(64).unwrap().to_vec()
    }

    fn into_stream(self) -> TcpStream {
        self.stream
    }
}

/// Deterministic multi-call pause gate with per-sequence release and an
/// abort switch so failing assertions never strand workers or hang shutdown.
struct GateState {
    next_seq: usize,
    paused: VecDeque<usize>,
    entered: usize,
    completed: usize,
    released: BTreeMap<usize, bool>,
    release_all: bool,
    limit: Option<usize>,
}

struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
    abort: AtomicBool,
}

impl Gate {
    fn new(limit: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GateState {
                next_seq: 0,
                paused: VecDeque::new(),
                entered: 0,
                completed: 0,
                released: BTreeMap::new(),
                release_all: false,
                limit,
            }),
            cv: Condvar::new(),
            abort: AtomicBool::new(false),
        })
    }

    fn pause_here(&self) -> Option<usize> {
        let mut st = self.state.lock().unwrap();
        let seq = st.next_seq;
        st.next_seq += 1;
        if let Some(limit) = st.limit {
            if seq >= limit {
                return None;
            }
        }
        st.entered += 1;
        st.paused.push_back(seq);
        self.cv.notify_all();
        let deadline = Instant::now() + DEADLINE;
        while !st.release_all
            && !self.abort.load(Ordering::Acquire)
            && !st.released.get(&seq).copied().unwrap_or(false)
        {
            let now = Instant::now();
            if now >= deadline {
                return Some(seq);
            }
            let (next, _) = self.cv.wait_timeout(st, deadline - now).unwrap();
            st = next;
        }
        Some(seq)
    }

    fn finish_here(&self) {
        let mut st = self.state.lock().unwrap();
        st.completed += 1;
        self.cv.notify_all();
    }

    fn wait_entered(&self, count: usize, timeout: Duration) -> bool {
        let mut st = self.state.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while st.entered < count {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self.cv.wait_timeout(st, deadline - now).unwrap();
            st = next;
        }
        true
    }

    fn wait_completed(&self, count: usize, timeout: Duration) -> bool {
        let mut st = self.state.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while st.completed < count {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self.cv.wait_timeout(st, deadline - now).unwrap();
            st = next;
        }
        true
    }

    fn entered(&self) -> usize {
        self.state.lock().unwrap().entered
    }

    fn release_one(&self) -> Option<usize> {
        let mut st = self.state.lock().unwrap();
        let seq = st.paused.pop_front()?;
        st.released.insert(seq, true);
        self.cv.notify_all();
        Some(seq)
    }

    fn release_all(&self) {
        let mut st = self.state.lock().unwrap();
        st.release_all = true;
        st.paused.clear();
        self.cv.notify_all();
    }

    fn abort(&self) {
        self.abort.store(true, Ordering::Release);
        self.release_all();
    }
}

/// Ensures any paused gate is released if a test panics before finishing.
struct GateGuard(Vec<Arc<Gate>>);
impl Drop for GateGuard {
    fn drop(&mut self) {
        for gate in &self.0 {
            gate.abort();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DispatchEvent {
    Read {
        serial: u64,
        offset: u64,
        length: u32,
    },
    Dir {
        serial: u64,
    },
}

struct ActiveReadGuard {
    state: Arc<SpyState>,
    serial: u64,
}

impl Drop for ActiveReadGuard {
    fn drop(&mut self) {
        let mut active = self.state.active_per_serial.lock().unwrap();
        if let Some(count) = active.get_mut(&self.serial) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                active.remove(&self.serial);
            }
        }
    }
}

struct GateFinishGuard {
    gate: Arc<Gate>,
    armed: bool,
}

impl Drop for GateFinishGuard {
    fn drop(&mut self) {
        if self.armed {
            self.gate.finish_here();
        }
    }
}

#[derive(Default)]
struct SpyState {
    read_gate: Mutex<Option<Arc<Gate>>>,
    read_gates: Mutex<BTreeMap<u64, Arc<Gate>>>,
    dir_gate: Mutex<Option<Arc<Gate>>>,
    getattr_gate: Mutex<Option<Arc<Gate>>>,
    mutate_gate: Mutex<Option<Arc<Gate>>>,
    panic_once_serial: Mutex<Option<u64>>,
    read_calls: AtomicUsize,
    dir_calls: AtomicUsize,
    observe_calls: AtomicUsize,
    getattr_calls: AtomicUsize,
    mutate_calls: AtomicUsize,
    getattr_entered: Mutex<Vec<mpsc::Sender<()>>>,
    mutate_entered: Mutex<Vec<mpsc::Sender<()>>>,
    read_files: Mutex<Vec<(u64, u64, u32)>>,
    events: Mutex<Vec<DispatchEvent>>,
    active_per_serial: Mutex<BTreeMap<u64, usize>>,
    max_active_per_serial: Mutex<BTreeMap<u64, usize>>,
}

impl SpyState {
    fn reset_getattr_gate(&self, gate: Option<Arc<Gate>>) {
        *self.getattr_gate.lock().unwrap() = gate;
    }

    fn reset_read_gate(&self, gate: Option<Arc<Gate>>) {
        *self.read_gate.lock().unwrap() = gate;
    }

    fn set_serial_read_gate(&self, serial: u64, gate: Option<Arc<Gate>>) {
        let mut gates = self.read_gates.lock().unwrap();
        if let Some(gate) = gate {
            gates.insert(serial, gate);
        } else {
            gates.remove(&serial);
        }
    }

    fn set_panic_once(&self, serial: u64) {
        *self.panic_once_serial.lock().unwrap() = Some(serial);
    }

    fn clear_trace(&self) {
        self.read_calls.store(0, Ordering::Release);
        self.dir_calls.store(0, Ordering::Release);
        self.read_files.lock().unwrap().clear();
        self.events.lock().unwrap().clear();
        self.active_per_serial.lock().unwrap().clear();
        self.max_active_per_serial.lock().unwrap().clear();
    }

    fn reads_for(&self, serial: u64) -> Vec<(u64, u32)> {
        self.read_files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|&(s, offset, length)| (s == serial).then_some((offset, length)))
            .collect()
    }

    fn read_count_for(&self, serial: u64) -> usize {
        self.read_files
            .lock()
            .unwrap()
            .iter()
            .filter(|&&(s, _, _)| s == serial)
            .count()
    }

    fn max_active_for(&self, serial: u64) -> usize {
        self.max_active_per_serial
            .lock()
            .unwrap()
            .get(&serial)
            .copied()
            .unwrap_or(0)
    }

    fn events(&self) -> Vec<DispatchEvent> {
        self.events.lock().unwrap().clone()
    }

    fn reset_dir_gate(&self, gate: Option<Arc<Gate>>) {
        *self.dir_gate.lock().unwrap() = gate;
    }

    fn subscribe_getattr(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        self.getattr_entered.lock().unwrap().push(tx);
        rx
    }

    fn subscribe_mutate(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        self.mutate_entered.lock().unwrap().push(tx);
        rx
    }
}

struct PoolSpy {
    inner: Arc<dyn MountServices>,
    state: Arc<SpyState>,
}

impl MountServices for PoolSpy {
    fn request(&self, fence: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
        Ok(Arc::new(PoolSpyRequest {
            inner: self.inner.request(fence)?,
            state: self.state.clone(),
        }))
    }
}

struct PoolSpyRequest {
    inner: Arc<dyn RequestServices>,
    state: Arc<SpyState>,
}

impl RequestServices for PoolSpyRequest {
    fn directory_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
        offset: u64,
        after: Option<Vec<u8>>,
        attributes: bool,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelDirectoryWindow>>> {
        self.state.dir_calls.fetch_add(1, Ordering::AcqRel);
        self.state
            .events
            .lock()
            .unwrap()
            .push(DispatchEvent::Dir { serial });
        let gate = self.state.dir_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            let paused = gate.pause_here();
            let reply = self
                .inner
                .directory_visit(mount, serial, handle, offset, after, attributes);
            return Box::pin(async move {
                let res = reply.await;
                if paused.is_some() {
                    gate.finish_here();
                }
                res
            });
        }
        self.inner
            .directory_visit(mount, serial, handle, offset, after, attributes)
    }

    fn directory_attributes(
        &self,
        scope: KernelDirectoryAttributeScope,
        candidates: Vec<KernelDirectoryAttributeCandidate>,
    ) -> ServiceFuture<'_, ServiceReply<Vec<KernelDirectoryAttribute>>> {
        self.inner.directory_attributes(scope, candidates)
    }

    fn publish_cookies(
        &self,
        offer: KernelCookieOffer,
        names: Vec<Vec<u8>>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.publish_cookies(offer, names)
    }

    fn close_directory(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.close_directory(mount, serial, handle)
    }

    fn read_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: Option<u64>,
        offset: u64,
        length: u32,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelWindow>>> {
        self.state.read_calls.fetch_add(1, Ordering::AcqRel);
        self.state
            .read_files
            .lock()
            .unwrap()
            .push((serial, offset, length));
        self.state.events.lock().unwrap().push(DispatchEvent::Read {
            serial,
            offset,
            length,
        });
        let active_guard = {
            let mut active = self.state.active_per_serial.lock().unwrap();
            let count = active.entry(serial).or_insert(0);
            *count += 1;
            let mut max_active = self.state.max_active_per_serial.lock().unwrap();
            let peak = max_active.entry(serial).or_insert(0);
            if *count > *peak {
                *peak = *count;
            }
            ActiveReadGuard {
                state: self.state.clone(),
                serial,
            }
        };
        let gate = self
            .state
            .read_gates
            .lock()
            .unwrap()
            .get(&serial)
            .cloned()
            .or_else(|| self.state.read_gate.lock().unwrap().clone());
        let should_panic = {
            let mut slot = self.state.panic_once_serial.lock().unwrap();
            if *slot == Some(serial) {
                *slot = None;
                true
            } else {
                false
            }
        };
        if let Some(gate) = gate {
            let paused = gate.pause_here();
            let finish = GateFinishGuard {
                gate,
                armed: paused.is_some(),
            };
            if should_panic {
                panic!("injected per-fh read_visit panic for serial {serial}");
            }
            let reply = self.inner.read_visit(mount, serial, handle, offset, length);
            return Box::pin(async move {
                let _active = active_guard;
                let _finish = finish;
                reply.await
            });
        }
        if should_panic {
            panic!("injected per-fh read_visit panic for serial {serial}");
        }
        let reply = self.inner.read_visit(mount, serial, handle, offset, length);
        Box::pin(async move {
            let _active = active_guard;
            reply.await
        })
    }

    fn close_file(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.close_file(mount, serial, handle)
    }

    fn provider_failure(&self) -> Result<Option<ServiceError>, ServiceError> {
        self.inner.provider_failure()
    }

    fn failed_base_read(&self, step: ServiceError) -> ServiceError {
        self.inner.failed_base_read(step)
    }

    fn observe_visit(
        &self,
        mount: KernelMount,
        request: u64,
        serial: u64,
        handle: Option<u64>,
        operation: KernelReadOperation,
        facts: Arc<VisitFacts>,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelReadOutcome>>> {
        self.state.observe_calls.fetch_add(1, Ordering::AcqRel);
        let is_getattr = matches!(operation, KernelReadOperation::Getattr { .. });
        if is_getattr {
            self.state.getattr_calls.fetch_add(1, Ordering::AcqRel);
            for tx in self.state.getattr_entered.lock().unwrap().drain(..) {
                let _ = tx.send(());
            }
            let gate = self.state.getattr_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                let paused = gate.pause_here();
                let reply = self
                    .inner
                    .observe_visit(mount, request, serial, handle, operation, facts);
                return Box::pin(async move {
                    let res = reply.await;
                    if paused.is_some() {
                        gate.finish_here();
                    }
                    res
                });
            }
        }
        self.inner
            .observe_visit(mount, request, serial, handle, operation, facts)
    }

    fn base(&self) -> ServiceFuture<'_, BaseView> {
        self.inner.base()
    }

    fn mutate_visit(
        &self,
        request: KernelVisitRequest,
    ) -> ServiceFuture<'_, ServiceReply<Arc<KernelMutationOutcome>>> {
        self.state.mutate_calls.fetch_add(1, Ordering::AcqRel);
        for tx in self.state.mutate_entered.lock().unwrap().drain(..) {
            let _ = tx.send(());
        }
        let gate = self.state.mutate_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            let paused = gate.pause_here();
            let reply = self.inner.mutate_visit(request);
            return Box::pin(async move {
                let res = reply.await;
                if paused.is_some() {
                    gate.finish_here();
                }
                res
            });
        }
        self.inner.mutate_visit(request)
    }

    fn recognize(&self, serial: u64, offset: u64, data: WriteData) -> ServiceFuture<'_, WriteData> {
        self.inner.recognize(serial, offset, data)
    }

    fn forget(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        lookup_owner: Option<u64>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.forget(mount, serial, count, lookup_owner)
    }

    fn forget_batch(
        &self,
        mount: KernelMount,
        forgets: Vec<(u64, u64)>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.forget_batch(mount, forgets)
    }

    fn release_mount(
        &self,
        mount: KernelMount,
        files: Vec<(u64, u64)>,
        directories: Vec<(u64, u64)>,
        lookups: Vec<(u64, u64)>,
    ) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.release_mount(mount, files, directories, lookups)
    }

    fn reserve_serial(&self) -> Result<Option<u64>, ServiceError> {
        self.inner.reserve_serial()
    }

    fn reply_attempted(&self, publication: Publication) -> ServiceFuture<'_, ServiceReply<()>> {
        self.inner.reply_attempted(publication)
    }
}

struct Fixture {
    path: PathBuf,
    rig: rig::Rig,
    state: Arc<SpyState>,
    server: layerfs_nfs::Server,
    addr: SocketAddr,
    root: Vec<u8>,
}

impl Fixture {
    fn new(case: &str, populate: impl FnOnce(&std::path::Path)) -> Self {
        let path = std::env::temp_dir().join(format!(
            "layerfs-nfs-worker-pool-{}-{case}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&path));
        let source = path.join("source");
        fs::create_dir_all(&source).unwrap();
        populate(&source);
        let rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
        let state = Arc::new(SpyState::default());
        let services = Arc::new(PoolSpy {
            inner: Arc::new(layerfs_daemon::Mounted(rig.bound.clone())),
            state: state.clone(),
        });
        let server = rig.export_services(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            services,
            UID,
            GID,
            false,
        );
        let addr = server.local_addr();
        let mut setup = RawClient::connect(addr);
        let root = setup.mnt(1, "/");
        drop(setup);
        Self {
            path,
            rig,
            state,
            server,
            addr,
            root,
        }
    }

    fn finish(self) {
        let (tx, rx) = mpsc::channel();
        let server = self.server;
        let stopper = thread::spawn(move || {
            let released = server.stop();
            let _ = tx.send(released);
        });
        let released = rx
            .recv_timeout(DEADLINE)
            .expect("Server::stop() did not finish within deadline");
        stopper.join().unwrap();
        let (_, outstanding) = self.rig.stop(released);
        assert_eq!(outstanding, 0, "all Store readers must close on stop");
        drop(fs::remove_dir_all(self.path));
    }
}

/// Starts `handles.len()` paused `READ` requests on distinct filehandles across
/// a helper connection so every `WorkerPool` thread (`4..=8`) is occupied inside
/// `read_visit` under per-filehandle serialization.
fn saturate_workers(addr: SocketAddr, handles: &[Vec<u8>], gate: &Arc<Gate>) -> RawClient {
    let count = handles.len();
    let mut helper = RawClient::connect(addr);
    let mut calls = Vec::with_capacity(count);
    for (i, handle) in handles.iter().enumerate() {
        calls.push(encode_read(9000 + i as u32, handle, 0, 3));
    }
    helper.send_batch(&calls);
    assert!(
        gate.wait_entered(count, DEADLINE),
        "expected {count} READ workers to enter read_visit, got {}",
        gate.entered()
    );
    helper
}

fn recv_exact_xid(
    client: &mut RawClient,
    expected: &mut BTreeMap<u32, Reply>,
    want_xid: u32,
) -> Reply {
    if let Some(reply) = expected.remove(&want_xid) {
        return reply;
    }
    loop {
        let reply = client.recv();
        if reply.xid == want_xid {
            return reply;
        }
        let xid = reply.xid;
        assert!(
            expected.insert(xid, reply).is_none(),
            "duplicate reply for xid {xid}"
        );
    }
}

// ---------------------------------------------------------------------------
// Group 1: Same-socket worker & inline reply interleaving
// ---------------------------------------------------------------------------

#[test]
fn inline_metadata_bypasses_paused_read_and_write_drains_all() {
    let fixture = Fixture::new("interleave", |src| {
        fs::write(src.join("file"), b"abc").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("file", src.join("link")).unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"file").unwrap();
    let (link, _) = setup.lookup(&fixture.root, b"link").unwrap();
    drop(setup);

    let read_gate = Gate::new(Some(1));
    let _guard = GateGuard(vec![read_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));
    let mutate_rx = fixture.state.subscribe_mutate();

    let mut conn = RawClient::connect(fixture.addr);
    // XID 1: paused READ worker (active == 1 > 0 on this connection).
    conn.send(&encode_read(1, &file, 0, 3));
    assert!(read_gate.wait_entered(1, DEADLINE));

    // Send all lightweight inline read-only RPCs while READ XID 1 is paused.
    conn.send(&encode_null(2));
    conn.send(&encode_getattr(3, &file));
    conn.send(&encode_lookup(4, &fixture.root, b"file"));
    conn.send(&encode_access(5, &file, 0x01));
    conn.send(&encode_readlink(6, &link));
    conn.send(&encode_fsstat(7, &fixture.root));
    conn.send(&encode_fsinfo(8, &fixture.root));
    conn.send(&encode_pathconf(9, &fixture.root));

    conn.set_read_timeout(INLINE_WAIT);
    let mut replies = BTreeMap::new();
    for xid in 2..=9u32 {
        let reply = recv_exact_xid(&mut conn, &mut replies, xid);
        match xid {
            2 => assert_eq!(reply.accept, 0),
            3 => assert_eq!(reply.decode_getattr_size().unwrap(), 3),
            4 => assert_eq!(reply.decode_lookup_handle().unwrap(), file),
            5 => assert_eq!(reply.decode_access().unwrap(), 0x01),
            6 => assert_eq!(reply.decode_readlink().unwrap(), b"file"),
            7..=9 => assert_eq!(reply.nfs_status().0, OK),
            _ => unreachable!(),
        }
    }
    assert_eq!(replies.len(), 0, "READ XID 1 must still be paused");

    // Mutating WRITE on the same connection must wait for READ XID 1 to drain.
    conn.send(&encode_write(10, &file, 0, b"Zbc"));
    assert!(
        mutate_rx.recv_timeout(HOLD_CHECK).is_err(),
        "WRITE must not enter mutate_visit while READ worker is still paused"
    );

    // Release READ XID 1: READ replies first, then WRITE runs and replies.
    read_gate.release_all();
    assert!(mutate_rx.recv_timeout(DEADLINE).is_ok());

    conn.set_read_timeout(DEADLINE);
    let read_reply = conn.recv();
    assert_eq!(read_reply.xid, 1);
    assert_eq!(read_reply.decode_read().unwrap(), (b"abc".to_vec(), true));

    let write_reply = conn.recv();
    assert_eq!(write_reply.xid, 10);
    assert_eq!(write_reply.decode_write_count().unwrap(), 3);

    // Now active == 0 fast path on the same connection.
    conn.send(&encode_getattr(11, &file));
    assert_eq!(conn.recv().decode_getattr_size().unwrap(), 3);
    conn.send(&encode_read(12, &file, 0, 3));
    let after = conn.recv();
    assert_eq!(after.xid, 12);
    assert_eq!(after.decode_read().unwrap(), (b"Zbc".to_vec(), true));

    drop(conn);
    fixture.finish();
}

#[test]
fn inline_metadata_completes_when_all_workers_are_paused() {
    let workers = pool_size();
    let fixture = Fixture::new("saturated-metadata", |src| {
        fs::write(src.join("file"), b"xyz").unwrap();
        for i in 0..(workers - 1) {
            fs::write(src.join(format!("sat_{i}")), b"xyz").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("file", src.join("link")).unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"file").unwrap();
    let (link, _) = setup.lookup(&fixture.root, b"link").unwrap();
    let sat_handles: Vec<Vec<u8>> = (0..(workers - 1))
        .map(|i| {
            setup
                .lookup(&fixture.root, format!("sat_{i}").as_bytes())
                .unwrap()
                .0
        })
        .collect();
    drop(setup);

    let read_gate = Gate::new(Some(workers));
    let _guard = GateGuard(vec![read_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));

    // First, saturate workers - 1 on distinct handles via a helper connection,
    // then pause the last worker on `active_conn` so `active_conn` has
    // `active == 1 > 0` AND zero free workers exist in the pool.
    let mut helper = saturate_workers(fixture.addr, &sat_handles, &read_gate);
    let mut active_conn = RawClient::connect(fixture.addr);
    active_conn.send(&encode_read(100, &file, 0, 3));
    assert!(read_gate.wait_entered(workers, DEADLINE));

    // On fix: all lightweight metadata run inline on `active_conn` under the
    // shared writer lock even with EVERY worker blocked on READ.
    // On base: `active > 0` pushes them to the saturated WorkerPool and times out.
    active_conn.set_read_timeout(INLINE_WAIT);
    for (xid, call) in [
        (101, encode_null(101)),
        (102, encode_getattr(102, &file)),
        (103, encode_lookup(103, &fixture.root, b"file")),
        (104, encode_access(104, &file, 0x01)),
        (105, encode_readlink(105, &link)),
        (106, encode_fsstat(106, &fixture.root)),
        (107, encode_fsinfo(107, &fixture.root)),
        (108, encode_pathconf(108, &fixture.root)),
    ] {
        active_conn.send(&call);
        let reply = active_conn.recv();
        assert_eq!(reply.xid, xid, "expected inline reply for xid {xid}");
        match xid {
            101 => assert_eq!(reply.accept, 0),
            102 => assert_eq!(reply.decode_getattr_size().unwrap(), 3),
            103 => assert_eq!(reply.decode_lookup_handle().unwrap(), file),
            104 => assert_eq!(reply.decode_access().unwrap(), 0x01),
            105 => assert_eq!(reply.decode_readlink().unwrap(), b"file"),
            106..=108 => assert_eq!(reply.nfs_status().0, OK),
            _ => unreachable!(),
        }
    }

    // Fresh connection with active == 0 (lock-free fast path) also completes.
    let mut idle_conn = RawClient::connect(fixture.addr);
    idle_conn.set_read_timeout(INLINE_WAIT);
    idle_conn.send(&encode_getattr(201, &file));
    assert_eq!(idle_conn.recv().decode_getattr_size().unwrap(), 3);
    idle_conn.send(&encode_lookup(202, &fixture.root, b"file"));
    assert_eq!(idle_conn.recv().decode_lookup_handle().unwrap(), file);
    idle_conn.send(&encode_access(203, &file, 0x01));
    assert_eq!(idle_conn.recv().decode_access().unwrap(), 0x01);

    // Release all paused READs and verify every reply arrives intact.
    read_gate.release_all();
    helper.set_read_timeout(DEADLINE);
    for _ in 0..(workers - 1) {
        let reply = helper.recv();
        assert_eq!(reply.decode_read().unwrap(), (b"xyz".to_vec(), true));
    }
    active_conn.set_read_timeout(DEADLINE);
    let r = active_conn.recv();
    assert_eq!(r.xid, 100);
    assert_eq!(r.decode_read().unwrap(), (b"xyz".to_vec(), true));

    drop(idle_conn);
    drop(active_conn);
    drop(helper);
    fixture.finish();
}

#[test]
fn parallel_window_does_not_push_idle_metadata_into_saturated_pool() {
    let workers = pool_size();
    let fixture = Fixture::new("no-parallel-window", |src| {
        fs::write(src.join("file"), b"win").unwrap();
        for i in 0..workers {
            fs::write(src.join(format!("sat_{i}")), b"win").unwrap();
        }
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"file").unwrap();
    let sat_handles: Vec<Vec<u8>> = (0..workers)
        .map(|i| {
            setup
                .lookup(&fixture.root, format!("sat_{i}").as_bytes())
                .unwrap()
                .0
        })
        .collect();
    drop(setup);

    // Trigger a pipelined READ burst on `conn` so base sets `parallel_window = 16`,
    // then wait for both READs to finish so `conn` is idle (`active == 0`).
    let mut conn = RawClient::connect(fixture.addr);
    conn.send_batch(&[encode_read(1, &file, 0, 3), encode_read(2, &file, 0, 3)]);
    let mut got = BTreeMap::new();
    for _ in 0..2 {
        let r = conn.recv();
        assert_eq!(r.decode_read().unwrap(), (b"win".to_vec(), true));
        got.insert(r.xid, ());
    }
    assert!(got.contains_key(&1) && got.contains_key(&2));

    // Saturate every worker from a second connection using distinct handles.
    let read_gate = Gate::new(Some(workers));
    let _guard = GateGuard(vec![read_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));
    let mut helper = saturate_workers(fixture.addr, &sat_handles, &read_gate);

    // On fix: `conn` runs GETATTR/LOOKUP/ACCESS inline because active == 0.
    // On base: `parallel_window > 0` dispatches them to the saturated pool.
    conn.set_read_timeout(INLINE_WAIT);
    conn.send(&encode_getattr(3, &file));
    assert_eq!(conn.recv().decode_getattr_size().unwrap(), 3);
    conn.send(&encode_lookup(4, &fixture.root, b"file"));
    assert_eq!(conn.recv().decode_lookup_handle().unwrap(), file);
    conn.send(&encode_access(5, &file, 0x01));
    assert_eq!(conn.recv().decode_access().unwrap(), 0x01);

    read_gate.release_all();
    helper.set_read_timeout(DEADLINE);
    for _ in 0..workers {
        assert_eq!(
            helper.recv().decode_read().unwrap(),
            (b"win".to_vec(), true)
        );
    }
    drop(conn);
    drop(helper);
    fixture.finish();
}

#[test]
fn concurrent_large_read_and_inline_metadata_preserve_frames() {
    const CHUNK: u32 = 256 * 1024;
    const CHUNKS: usize = 8;
    let payload = pattern_bytes(0xC0FFEE, CHUNK as usize * CHUNKS);
    let fixture = Fixture::new("large-interleave", |src| {
        fs::write(src.join("big.bin"), &payload).unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"big.bin").unwrap();
    drop(setup);

    let mut conn = RawClient::connect(fixture.addr);
    let mut expected_reads = BTreeMap::new();
    let mut expected_meta = BTreeMap::new();
    let mut batch = Vec::new();
    let mut next_xid = 1u32;
    for i in 0..CHUNKS {
        let offset = (i * CHUNK as usize) as u64;
        let xid = next_xid;
        next_xid += 1;
        batch.push(encode_read(xid, &file, offset, CHUNK));
        expected_reads.insert(xid, (i * CHUNK as usize, (i + 1) * CHUNK as usize));

        // Interleave lightweight metadata calls between large 256 KiB READs.
        let ga_xid = next_xid;
        next_xid += 1;
        batch.push(encode_getattr(ga_xid, &file));
        expected_meta.insert(ga_xid, "getattr");

        let lk_xid = next_xid;
        next_xid += 1;
        batch.push(encode_lookup(lk_xid, &fixture.root, b"big.bin"));
        expected_meta.insert(lk_xid, "lookup");

        let ac_xid = next_xid;
        next_xid += 1;
        batch.push(encode_access(ac_xid, &file, 0x01));
        expected_meta.insert(ac_xid, "access");
    }
    let total = batch.len();
    // Send on a writer thread so the client drains large replies concurrently
    // without blocking on loopback TCP send buffers.
    let writer_stream = conn.stream.try_clone().unwrap();
    let sender = thread::spawn(move || {
        let mut w = writer_stream;
        for call in batch {
            write_record(&mut w, &call).unwrap();
        }
    });

    for _ in 0..total {
        let reply = conn.recv();
        if let Some((start, end)) = expected_reads.remove(&reply.xid) {
            let (data, eof) = reply.decode_read().unwrap();
            assert_eq!(
                data.len(),
                end - start,
                "read length mismatch for xid {}",
                reply.xid
            );
            assert_eq!(
                data,
                payload[start..end],
                "read content mismatch for xid {}",
                reply.xid
            );
            assert_eq!(eof, end == payload.len());
        } else if let Some(kind) = expected_meta.remove(&reply.xid) {
            match kind {
                "getattr" => assert_eq!(reply.decode_getattr_size().unwrap(), payload.len() as u64),
                "lookup" => assert_eq!(reply.decode_lookup_handle().unwrap(), file),
                "access" => assert_eq!(reply.decode_access().unwrap(), 0x01),
                _ => unreachable!(),
            }
        } else {
            panic!("unexpected or duplicate reply xid {}", reply.xid);
        }
    }
    sender.join().unwrap();
    assert!(expected_reads.is_empty() && expected_meta.is_empty());

    drop(conn);
    fixture.finish();
}

// ---------------------------------------------------------------------------
// Group 2: 32 in-flight backpressure & mutating drain
// ---------------------------------------------------------------------------

#[test]
fn inflight_cap_32_blocks_then_wakes_and_write_drains_before_mutating() {
    let total_reads = MAX_INFLIGHT + 1;
    let fixture = Fixture::new("cap-32", |src| {
        fs::write(src.join("file"), b"0123456789").unwrap();
        for i in 1..total_reads {
            fs::write(src.join(format!("f{i:02}")), b"0123456789").unwrap();
        }
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"file").unwrap();
    let mut read_handles = Vec::with_capacity(total_reads);
    read_handles.push(file.clone());
    for i in 1..total_reads {
        read_handles.push(
            setup
                .lookup(&fixture.root, format!("f{i:02}").as_bytes())
                .unwrap()
                .0,
        );
    }
    drop(setup);

    let workers = pool_size();
    let read_gate = Gate::new(Some(total_reads));
    let _guard = GateGuard(vec![read_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));
    let getattr_rx = fixture.state.subscribe_getattr();
    let mutate_rx = fixture.state.subscribe_mutate();

    let mut conn = RawClient::connect(fixture.addr);
    // Fill the per-connection inflight window to exactly MAX_INFLIGHT (32)
    // across distinct handles so all workers enter read_visit concurrently.
    let initial: Vec<Vec<u8>> = (1..=MAX_INFLIGHT as u32)
        .map(|xid| encode_read(xid, &read_handles[(xid - 1) as usize], 0, 10))
        .collect();
    conn.send_batch(&initial);
    assert!(
        read_gate.wait_entered(workers, DEADLINE),
        "expected {workers} workers paused inside read_visit"
    );

    // Send READ #33 (blocks in inflight.acquire() at count == 32) followed by
    // inline GETATTR #34. While all 32 slots are occupied, GETATTR #34 cannot be
    // read by the connection thread yet.
    conn.send_batch(&[
        encode_read(33, &read_handles[MAX_INFLIGHT], 0, 10),
        encode_getattr(34, &file),
    ]);
    assert!(
        getattr_rx.recv_timeout(HOLD_CHECK).is_err(),
        "GETATTR #34 should wait behind READ #33 while inflight == MAX_INFLIGHT"
    );

    // Release exactly ONE paused READ: count drops 32 -> 31, which must wake
    // inflight.acquire() so READ #33 is queued and GETATTR #34 runs inline
    // even while all worker threads remain paused.
    assert!(read_gate.release_one().is_some());
    let mut replies = BTreeMap::new();
    conn.set_read_timeout(INLINE_WAIT);
    let ga_reply = recv_exact_xid(&mut conn, &mut replies, 34);
    assert_eq!(ga_reply.xid, 34);
    assert_eq!(ga_reply.decode_getattr_size().unwrap(), 10);

    // Queue a mutating WRITE #35 behind the remaining 32 in-flight READs.
    conn.send(&encode_write(35, &file, 0, b"ABCDEFGHIJ"));

    // Release READs one by one until all 33 have entered and 32 have completed,
    // leaving exactly 1 paused READ. WRITE #35 must NOT enter mutate_visit.
    let mut released_count = 1usize; // we already released 1 above
    while released_count < total_reads - 1 {
        assert!(
            read_gate.wait_entered(released_count + 1, DEADLINE),
            "expected read #{} to enter read_visit",
            released_count + 1
        );
        assert!(read_gate.release_one().is_some());
        released_count += 1;
    }
    assert!(
        read_gate.wait_entered(total_reads, DEADLINE),
        "expected final read #{total_reads} to enter read_visit"
    );
    assert!(
        read_gate.wait_completed(total_reads - 1, DEADLINE),
        "expected {} reads to complete",
        total_reads - 1
    );
    assert!(
        mutate_rx.recv_timeout(HOLD_CHECK).is_err(),
        "WRITE #35 must wait for the very last in-flight READ before mutate_visit"
    );

    // Release the final READ: WRITE #35 must drain cleanly and execute.
    assert!(read_gate.release_one().is_some());
    assert!(
        mutate_rx.recv_timeout(DEADLINE).is_ok(),
        "WRITE #35 did not execute after all READs drained"
    );

    conn.set_read_timeout(DEADLINE);
    for xid in 1..=33u32 {
        let r = recv_exact_xid(&mut conn, &mut replies, xid);
        assert_eq!(r.decode_read().unwrap(), (b"0123456789".to_vec(), true));
    }
    let w = recv_exact_xid(&mut conn, &mut replies, 35);
    assert_eq!(w.decode_write_count().unwrap(), 10);
    assert!(replies.is_empty());

    // Confirm updated bytes after draining.
    conn.send(&encode_read(36, &file, 0, 10));
    assert_eq!(
        conn.recv().decode_read().unwrap(),
        (b"ABCDEFGHIJ".to_vec(), true)
    );

    drop(conn);
    fixture.finish();
}

#[test]
fn remove_drains_32_inflight_reads_and_never_hangs() {
    let workers = pool_size();
    let fixture = Fixture::new("cap-32-remove", |src| {
        fs::write(src.join("victim"), b"keep-me").unwrap();
        for i in 1..workers {
            fs::write(src.join(format!("keep_{i}")), b"keep-me").unwrap();
        }
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"victim").unwrap();
    let mut handles = Vec::with_capacity(workers);
    handles.push(file.clone());
    for i in 1..workers {
        handles.push(
            setup
                .lookup(&fixture.root, format!("keep_{i}").as_bytes())
                .unwrap()
                .0,
        );
    }
    drop(setup);

    let read_gate = Gate::new(Some(workers));
    let _guard = GateGuard(vec![read_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));
    let mutate_rx = fixture.state.subscribe_mutate();

    let mut conn = RawClient::connect(fixture.addr);
    let mut batch: Vec<Vec<u8>> = (1..=MAX_INFLIGHT as u32)
        .map(|xid| encode_read(xid, &handles[(xid - 1) as usize % handles.len()], 0, 7))
        .collect();
    batch.push(encode_remove(33, &fixture.root, b"victim"));
    conn.send_batch(&batch);

    assert!(read_gate.wait_entered(workers, DEADLINE));
    assert!(
        mutate_rx.recv_timeout(HOLD_CHECK).is_err(),
        "REMOVE must wait until all 32 in-flight READs drain"
    );

    read_gate.release_all();
    assert!(mutate_rx.recv_timeout(DEADLINE).is_ok());

    let mut replies = BTreeMap::new();
    for xid in 1..=MAX_INFLIGHT as u32 {
        let r = recv_exact_xid(&mut conn, &mut replies, xid);
        assert_eq!(r.decode_read().unwrap(), (b"keep-me".to_vec(), true));
    }
    let rm = recv_exact_xid(&mut conn, &mut replies, 33);
    assert_eq!(rm.nfs_status().0, OK);
    assert!(replies.is_empty());

    // Subsequent READ must observe STALE after REMOVE.
    conn.send(&encode_read(34, &file, 0, 7));
    assert_eq!(conn.recv().decode_read(), Err(STALE));

    drop(conn);
    fixture.finish();
}

// ---------------------------------------------------------------------------
// Group 3: Write errors & shutdown
// ---------------------------------------------------------------------------

#[test]
fn worker_write_error_shuts_down_socket_and_skips_followup_mutation() {
    let payload = pattern_bytes(0xBEEF, 256 * 1024);
    let fixture = Fixture::new("worker-write-err", |src| {
        fs::write(src.join("file"), &payload).unwrap();
        fs::write(src.join("file2"), &payload).unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"file").unwrap();
    let (file2, _) = setup.lookup(&fixture.root, b"file2").unwrap();
    drop(setup);

    let read_gate = Gate::new(Some(2));
    let _guard = GateGuard(vec![read_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));

    let mut conn = RawClient::connect(fixture.addr);
    // Queue 2 paused READs on distinct handles followed by a WRITE; the WRITE waits in inflight.drain().
    conn.send_batch(&[
        encode_read(1, &file, 0, 256 * 1024),
        encode_read(2, &file2, 0, 256 * 1024),
        encode_write(3, &file, 0, b"CORRUPTED"),
    ]);
    assert!(read_gate.wait_entered(2, DEADLINE));

    // Inject immediate TCP RST on the peer socket and wait briefly for loopback delivery.
    reset_close(conn.into_stream());
    thread::sleep(Duration::from_millis(50));

    // Release READs: worker write fails, shuts down socket, sets write_err = true;
    // the queued WRITE must NOT execute after inflight.drain().
    read_gate.release_all();
    thread::sleep(Duration::from_millis(100));

    assert_eq!(
        fixture.state.mutate_calls.load(Ordering::Acquire),
        0,
        "follow-up WRITE must not execute after worker write error"
    );

    // Server remains healthy for other connections and stops cleanly.
    let mut check = client::Client::connect(fixture.addr, UID, GID);
    let (got, eof) = check.read(&file, 0, 16).unwrap();
    assert!(!eof);
    assert_eq!(got, payload[..16]);
    drop(check);
    fixture.finish();
}

#[test]
fn active_inline_write_error_shuts_down_socket_and_skips_followup_mutation() {
    let fixture = Fixture::new("active-inline-write-err", |src| {
        fs::write(src.join("file"), b"orig").unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"file").unwrap();
    drop(setup);

    let read_gate = Gate::new(Some(1));
    let getattr_gate = Gate::new(Some(1));
    let _guard = GateGuard(vec![read_gate.clone(), getattr_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));
    fixture.state.reset_getattr_gate(Some(getattr_gate.clone()));

    let mut conn = RawClient::connect(fixture.addr);
    // Pause READ XID 1 so active == 1 > 0 when GETATTR XID 2 writes its reply.
    conn.send(&encode_read(1, &file, 0, 4));
    assert!(read_gate.wait_entered(1, DEADLINE));

    // Send inline GETATTR followed by mutating WRITE.
    conn.send_batch(&[encode_getattr(2, &file), encode_write(3, &file, 0, b"NOPE")]);
    assert!(getattr_gate.wait_entered(1, DEADLINE));

    // Reset client socket so the active inline GETATTR reply write errors.
    reset_close(conn.into_stream());
    thread::sleep(Duration::from_millis(50));

    // Release GETATTR first (triggers active > 0 inline write error -> shutdown + write_err),
    // then release the paused READ worker.
    getattr_gate.release_all();
    thread::sleep(Duration::from_millis(50));
    read_gate.release_all();
    thread::sleep(Duration::from_millis(100));

    assert_eq!(
        fixture.state.mutate_calls.load(Ordering::Acquire),
        0,
        "follow-up WRITE must not execute after active inline write error"
    );

    let mut check = client::Client::connect(fixture.addr, UID, GID);
    assert_eq!(check.read(&file, 0, 4).unwrap(), (b"orig".to_vec(), true));
    drop(check);
    fixture.finish();
}

#[test]
fn idle_inline_write_error_exits_connection_cleanly() {
    let fixture = Fixture::new("idle-inline-write-err", |src| {
        fs::write(src.join("file"), b"safe").unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"file").unwrap();
    drop(setup);

    // No READ sent on this connection: active == 0 fast path.
    let getattr_gate = Gate::new(Some(1));
    let _guard = GateGuard(vec![getattr_gate.clone()]);
    fixture.state.reset_getattr_gate(Some(getattr_gate.clone()));

    let mut conn = RawClient::connect(fixture.addr);
    conn.send_batch(&[encode_getattr(1, &file), encode_write(2, &file, 0, b"BAD!")]);
    assert!(getattr_gate.wait_entered(1, DEADLINE));

    reset_close(conn.into_stream());
    thread::sleep(Duration::from_millis(50));
    getattr_gate.release_all();
    thread::sleep(Duration::from_millis(100));

    assert_eq!(
        fixture.state.mutate_calls.load(Ordering::Acquire),
        0,
        "follow-up WRITE must not execute after idle inline write error"
    );

    // Another connection must remain completely unaffected.
    let mut check = client::Client::connect(fixture.addr, UID, GID);
    assert_eq!(check.read(&file, 0, 4).unwrap(), (b"safe".to_vec(), true));
    assert_eq!(check.write(&file, 0, b"ok!!").unwrap().0, 4);
    assert_eq!(check.read(&file, 0, 4).unwrap(), (b"ok!!".to_vec(), true));
    drop(check);
    fixture.finish();
}

#[test]
fn eof_and_server_stop_drain_inflight_and_join_bounded() {
    let fixture = Fixture::new("eof-stop", |src| {
        fs::write(src.join("file"), b"data").unwrap();
        for i in 1..4 {
            fs::write(src.join(format!("file{i}")), b"data").unwrap();
        }
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"file").unwrap();
    let mut stop_files = vec![file.clone()];
    for i in 1..4 {
        stop_files.push(
            setup
                .lookup(&fixture.root, format!("file{i}").as_bytes())
                .unwrap()
                .0,
        );
    }
    drop(setup);

    // Part A: client sends graceful EOF (FIN) while a READ worker is paused.
    let read_gate_a = Gate::new(Some(1));
    let _guard_a = GateGuard(vec![read_gate_a.clone()]);
    fixture.state.reset_read_gate(Some(read_gate_a.clone()));
    let mut c_eof = RawClient::connect(fixture.addr);
    c_eof.send(&encode_read(1, &file, 0, 4));
    assert!(read_gate_a.wait_entered(1, DEADLINE));
    c_eof.stream.shutdown(Shutdown::Write).unwrap();
    read_gate_a.release_all();
    assert!(read_gate_a.wait_completed(1, DEADLINE));
    drop(c_eof);

    // Part B: Server::stop() with multiple connections and paused READs on
    // distinct handles must wait for drain, release all resources, and join
    // cleanly within deadline.
    let read_gate_b = Gate::new(Some(4));
    let _guard_b = GateGuard(vec![read_gate_b.clone()]);
    fixture.state.reset_read_gate(Some(read_gate_b.clone()));
    let mut conns = Vec::new();
    for (i, fh) in stop_files.iter().enumerate() {
        let mut c = RawClient::connect(fixture.addr);
        c.send(&encode_read(100 + i as u32, fh, 0, 4));
        conns.push(c);
    }
    assert!(read_gate_b.wait_entered(4, DEADLINE));

    let (done_tx, done_rx) = mpsc::channel();
    let server = fixture.server;
    let stopper = thread::spawn(move || {
        let released = server.stop();
        let _ = done_tx.send(released);
    });
    // Server::stop() must drain paused workers before returning.
    assert!(
        done_rx.recv_timeout(HOLD_CHECK).is_err(),
        "Server::stop() returned before paused READ workers drained"
    );
    read_gate_b.release_all();
    let released = done_rx
        .recv_timeout(DEADLINE)
        .expect("Server::stop() did not join within deadline after releasing workers");
    stopper.join().unwrap();
    drop(conns);
    let (_, outstanding) = fixture.rig.stop(released);
    assert_eq!(outstanding, 0);
    drop(fs::remove_dir_all(fixture.path));
}

// ---------------------------------------------------------------------------
// Group 4: READDIR / READDIRPLUS dispatch boundary & concurrent reads
// ---------------------------------------------------------------------------

#[test]
fn lone_readdir_and_readdirplus_run_inline_while_workers_saturated() {
    let workers = pool_size();
    let fixture = Fixture::new("lone-readdir", |src| {
        for i in 0..workers {
            fs::write(src.join(format!("anchor_{i}")), b"a").unwrap();
        }
        let dir = src.join("sub");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..5 {
            fs::write(dir.join(format!("e{i}")), format!("v{i}")).unwrap();
        }
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let anchors: Vec<Vec<u8>> = (0..workers)
        .map(|i| {
            setup
                .lookup(&fixture.root, format!("anchor_{i}").as_bytes())
                .unwrap()
                .0
        })
        .collect();
    let (sub, _) = setup.lookup(&fixture.root, b"sub").unwrap();
    drop(setup);

    let read_gate = Gate::new(Some(workers));
    let _guard = GateGuard(vec![read_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));
    let mut helper = saturate_workers(fixture.addr, &anchors, &read_gate);

    // Fresh connection (active == 0, no buffered record): lone READDIR and
    // lone READDIRPLUS must run inline on the connection thread even though
    // every pool worker is paused on READ.
    // On base: procs 16/17 always dispatch to the saturated worker pool and time out.
    let mut conn = RawClient::connect(fixture.addr);
    conn.set_read_timeout(INLINE_WAIT);

    conn.send(&encode_readdir(1, &sub, 0, 0, 64 * 1024, false));
    let rdir = conn.recv();
    assert_eq!(rdir.xid, 1);
    let names = rdir.decode_readdir_names(false).unwrap();
    assert!(names.contains(&b"e0".to_vec()) && names.contains(&b"e4".to_vec()));

    conn.send(&encode_readdir(2, &sub, 0, 0, 64 * 1024, true));
    let rplus = conn.recv();
    assert_eq!(rplus.xid, 2);
    let plus_names = rplus.decode_readdir_names(true).unwrap();
    assert!(plus_names.contains(&b"e0".to_vec()) && plus_names.contains(&b"e4".to_vec()));

    read_gate.release_all();
    helper.set_read_timeout(DEADLINE);
    for _ in 0..workers {
        assert_eq!(helper.recv().decode_read().unwrap(), (b"a".to_vec(), true));
    }
    drop(conn);
    drop(helper);
    fixture.finish();
}

#[test]
fn pipelined_readdir_and_readdirplus_dispatch_to_worker_pool() {
    let fixture = Fixture::new("pipelined-readdir", |src| {
        fs::write(src.join("anchor"), b"a").unwrap();
        let dir = src.join("sub");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..4 {
            fs::write(dir.join(format!("f{i}")), format!("body-{i}")).unwrap();
        }
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (anchor, _) = setup.lookup(&fixture.root, b"anchor").unwrap();
    let (sub, _) = setup.lookup(&fixture.root, b"sub").unwrap();
    drop(setup);

    // (a) Trigger via records.has_buffered(): send READDIR(+PLUS) + GETATTR in
    //     ONE write_all on a fresh connection with active == 0.
    //     GETATTR can reply while directory_visit is paused ONLY if the listing
    //     was dispatched to the worker pool.
    for (label, plus, base_xid) in [("readdir", false, 10u32), ("readdirplus", true, 20u32)] {
        let dir_gate = Gate::new(Some(1));
        let _guard = GateGuard(vec![dir_gate.clone()]);
        fixture.state.reset_dir_gate(Some(dir_gate.clone()));

        let mut conn = RawClient::connect(fixture.addr);
        conn.send_batch(&[
            encode_readdir(base_xid, &sub, 0, 0, 64 * 1024, plus),
            encode_getattr(base_xid + 1, &anchor),
        ]);
        assert!(
            dir_gate.wait_entered(1, DEADLINE),
            "{label} (buffered) did not enter directory_visit"
        );
        conn.set_read_timeout(INLINE_WAIT);
        let ga = conn.recv();
        assert_eq!(
            ga.xid,
            base_xid + 1,
            "GETATTR must overtake paused buffered {label}"
        );
        assert_eq!(ga.decode_getattr_size().unwrap(), 1);

        dir_gate.release_all();
        conn.set_read_timeout(DEADLINE);
        let dir_reply = conn.recv();
        assert_eq!(dir_reply.xid, base_xid);
        let names = dir_reply.decode_readdir_names(plus).unwrap();
        assert!(names.contains(&b"f0".to_vec()) && names.contains(&b"f3".to_vec()));
        drop(conn);
        fixture.state.reset_dir_gate(None);
    }

    // (b) Trigger via inflight.active() > 0: send READDIR(+PLUS) as its own
    //     write while a READ is paused on the same connection.
    for (label, plus, base_xid) in [("readdir", false, 30u32), ("readdirplus", true, 40u32)] {
        let read_gate = Gate::new(Some(1));
        let dir_gate = Gate::new(Some(1));
        let _guard = GateGuard(vec![read_gate.clone(), dir_gate.clone()]);
        fixture.state.reset_read_gate(Some(read_gate.clone()));
        fixture.state.reset_dir_gate(Some(dir_gate.clone()));

        let mut conn = RawClient::connect(fixture.addr);
        conn.send(&encode_read(base_xid, &anchor, 0, 1));
        assert!(read_gate.wait_entered(1, DEADLINE));

        conn.send(&encode_readdir(base_xid + 1, &sub, 0, 0, 64 * 1024, plus));
        assert!(
            dir_gate.wait_entered(1, DEADLINE),
            "{label} (active > 0) did not enter directory_visit"
        );

        conn.send(&encode_getattr(base_xid + 2, &anchor));
        conn.set_read_timeout(INLINE_WAIT);
        let ga = conn.recv();
        assert_eq!(
            ga.xid,
            base_xid + 2,
            "GETATTR must overtake paused active-window {label}"
        );
        assert_eq!(ga.decode_getattr_size().unwrap(), 1);

        dir_gate.release_all();
        read_gate.release_all();
        conn.set_read_timeout(DEADLINE);
        let mut replies = BTreeMap::new();
        assert_eq!(
            recv_exact_xid(&mut conn, &mut replies, base_xid)
                .decode_read()
                .unwrap(),
            (b"a".to_vec(), true)
        );
        let dir_names = recv_exact_xid(&mut conn, &mut replies, base_xid + 1)
            .decode_readdir_names(plus)
            .unwrap();
        assert!(dir_names.contains(&b"f0".to_vec()) && dir_names.contains(&b"f3".to_vec()));
        assert!(replies.is_empty());

        drop(conn);
        fixture.state.reset_read_gate(None);
        fixture.state.reset_dir_gate(None);
    }

    fixture.finish();
}

#[test]
fn concurrent_reads_are_not_serialized_on_one_or_multiple_connections() {
    let fixture = Fixture::new("concurrent-reads", |src| {
        fs::write(src.join("first"), b"FIRST!").unwrap();
        fs::write(src.join("second"), b"SECOND").unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (first, _) = setup.lookup(&fixture.root, b"first").unwrap();
    let (second, _) = setup.lookup(&fixture.root, b"second").unwrap();
    drop(setup);

    // Same-connection pipeline: READ #2 completes while READ #1 is paused.
    let read_gate = Gate::new(Some(1));
    let _guard = GateGuard(vec![read_gate.clone()]);
    fixture.state.reset_read_gate(Some(read_gate.clone()));

    let mut conn = RawClient::connect(fixture.addr);
    conn.send(&encode_read(1, &first, 0, 6));
    assert!(read_gate.wait_entered(1, DEADLINE));

    conn.send(&encode_read(2, &second, 0, 6));
    conn.set_read_timeout(INLINE_WAIT);
    let r2 = conn.recv();
    assert_eq!(r2.xid, 2);
    assert_eq!(r2.decode_read().unwrap(), (b"SECOND".to_vec(), true));

    // Multi-connection: 3 more connections read while READ #1 is still paused.
    thread::scope(|scope| {
        let mut others = Vec::new();
        for i in 0..3u32 {
            let addr = fixture.addr;
            let h = second.clone();
            others.push(scope.spawn(move || {
                let mut c = RawClient::connect(addr);
                c.set_read_timeout(INLINE_WAIT);
                c.send(&encode_read(10 + i, &h, 0, 6));
                let r = c.recv();
                assert_eq!(r.xid, 10 + i);
                assert_eq!(r.decode_read().unwrap(), (b"SECOND".to_vec(), true));
            }));
        }
        for t in others {
            t.join().unwrap();
        }
    });

    read_gate.release_all();
    conn.set_read_timeout(DEADLINE);
    let r1 = conn.recv();
    assert_eq!(r1.xid, 1);
    assert_eq!(r1.decode_read().unwrap(), (b"FIRST!".to_vec(), true));

    drop(conn);
    fixture.finish();
}

// ---------------------------------------------------------------------------
// Group 5: WorkerPool concurrent startup & bounded shutdown
// ---------------------------------------------------------------------------

#[test]
fn concurrent_first_read_burst_serves_once_and_stops_cleanly() {
    const CLIENTS: usize = 16;
    const FILE_BYTES: usize = 64 * 1024;
    let payloads: Vec<(String, Vec<u8>)> = (0..CLIENTS)
        .map(|i| {
            (
                format!("b{i:02}.bin"),
                pattern_bytes(700 + i as u64, FILE_BYTES),
            )
        })
        .collect();
    let fixture = Fixture::new("startup-burst", |src| {
        for (name, bytes) in &payloads {
            fs::write(src.join(name), bytes).unwrap();
        }
    });

    // All clients connect and look up before any READ is ever sent, so the
    // WorkerPool has not been started yet when the barrier releases.
    assert_eq!(fixture.state.read_calls.load(Ordering::Acquire), 0);
    let barrier = Arc::new(Barrier::new(CLIENTS));
    let addr = fixture.addr;
    let root = fixture.root.clone();

    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(CLIENTS);
        for (idx, (name, want)) in payloads.iter().enumerate() {
            let barrier = barrier.clone();
            let root = root.clone();
            handles.push(scope.spawn(move || {
                let mut conn = RawClient::connect(addr);
                let lk_xid = 100 + idx as u32;
                conn.send(&encode_lookup(lk_xid, &root, name.as_bytes()));
                let lk = conn.recv();
                assert_eq!(lk.xid, lk_xid);
                let fh = lk.decode_lookup_handle().unwrap();

                barrier.wait();
                let r_xid = 200 + idx as u32;
                conn.send(&encode_read(r_xid, &fh, 0, FILE_BYTES as u32));
                let r = conn.recv();
                assert_eq!(r.xid, r_xid);
                let (got, eof) = r.decode_read().unwrap();
                assert!(eof);
                assert_eq!(&got, want, "payload mismatch for {name}");

                // Second wave: steady-state started == true fast path with pipelined GETATTR.
                let r2_xid = 300 + idx as u32;
                let ga_xid = 400 + idx as u32;
                conn.send_batch(&[
                    encode_read(r2_xid, &fh, 0, FILE_BYTES as u32),
                    encode_getattr(ga_xid, &fh),
                ]);
                let mut map = BTreeMap::new();
                let r2 = recv_exact_xid(&mut conn, &mut map, r2_xid);
                let (got2, eof2) = r2.decode_read().unwrap();
                assert!(eof2);
                assert_eq!(&got2, want, "wave-2 payload mismatch for {name}");
                let ga = recv_exact_xid(&mut conn, &mut map, ga_xid);
                assert_eq!(ga.decode_getattr_size().unwrap(), FILE_BYTES as u64);
                assert!(map.is_empty());
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    });

    // Each of the 16 files was read twice (wave 1 + wave 2): exact-once per request.
    assert_eq!(
        fixture.state.read_calls.load(Ordering::Acquire),
        CLIENTS * 2
    );
    fixture.finish();
}

// ---------------------------------------------------------------------------
// Group 6: Per-filehandle FIFO lane invariants & malformed handle handling
// ---------------------------------------------------------------------------

fn probe_serial(addr: SocketAddr, handle: &[u8], state: &SpyState, xid: u32) -> u64 {
    let before = state.read_files.lock().unwrap().len();
    let mut conn = RawClient::connect(addr);
    conn.send(&encode_read(xid, handle, 0, 1));
    let reply = conn.recv();
    assert_eq!(reply.xid, xid);
    assert_eq!(reply.decode_read().unwrap().0.len(), 1);
    let reads = state.read_files.lock().unwrap();
    assert!(reads.len() > before, "probe READ did not enter read_visit");
    reads.last().unwrap().0
}

fn barrier_getattr(
    conn: &mut RawClient,
    handle: &[u8],
    xid: u32,
    replies: &mut BTreeMap<u32, Reply>,
) {
    conn.send(&encode_getattr(xid, handle));
    let ga = recv_exact_xid(conn, replies, xid);
    assert!(ga.decode_getattr_size().is_ok());
}

#[test]
fn same_filehandle_reads_are_fifo_and_single_concurrency_across_connections() {
    let payload = pattern_bytes(0xF1F0_5EED, 4096);
    let fixture = Fixture::new("fh-fifo-single-cross", |src| {
        fs::write(src.join("fifo.bin"), &payload).unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"fifo.bin").unwrap();
    drop(setup);

    let serial = probe_serial(fixture.addr, &file, &fixture.state, 1);
    fixture.state.clear_trace();

    // Part A: single connection pipelined burst on one filehandle.
    let specs_single: [(u32, u64, u32); 6] = [
        (11, 0, 17),
        (12, 100, 19),
        (13, 200, 23),
        (14, 300, 29),
        (15, 400, 31),
        (16, 500, 37),
    ];
    let gate_a = Gate::new(Some(specs_single.len()));
    let _guard_a = GateGuard(vec![gate_a.clone()]);
    fixture
        .state
        .set_serial_read_gate(serial, Some(gate_a.clone()));

    let mut conn1 = RawClient::connect(fixture.addr);
    let mut batch: Vec<Vec<u8>> = specs_single
        .iter()
        .map(|&(xid, off, len)| encode_read(xid, &file, off, len))
        .collect();
    batch.push(encode_getattr(99, &file));
    conn1.send_batch(&batch);
    assert!(gate_a.wait_entered(1, DEADLINE));

    let mut replies1 = BTreeMap::new();
    let ga = recv_exact_xid(&mut conn1, &mut replies1, 99);
    assert_eq!(ga.decode_getattr_size().unwrap(), payload.len() as u64);
    assert_eq!(gate_a.entered(), 1);
    assert_eq!(fixture.state.read_count_for(serial), 1);
    assert_eq!(fixture.state.max_active_for(serial), 1);

    for step in 2..=specs_single.len() {
        assert!(gate_a.release_one().is_some());
        assert!(gate_a.wait_entered(step, DEADLINE));
        assert_eq!(
            fixture.state.max_active_for(serial),
            1,
            "single-conn step {step}: same-FH read_visit concurrency exceeded 1"
        );
    }
    assert!(gate_a.release_one().is_some());

    for &(xid, off, len) in &specs_single {
        let reply = recv_exact_xid(&mut conn1, &mut replies1, xid);
        let (data, eof) = reply.decode_read().unwrap();
        let start = off as usize;
        assert_eq!(data, payload[start..start + len as usize]);
        assert!(!eof);
    }
    assert!(replies1.is_empty());
    assert_eq!(
        fixture.state.reads_for(serial),
        specs_single
            .iter()
            .map(|&(_, off, len)| (off, len))
            .collect::<Vec<_>>()
    );
    assert_eq!(fixture.state.max_active_for(serial), 1);

    // Part B: two concurrent connections alternating READs on the same filehandle.
    fixture.state.set_serial_read_gate(serial, None);
    fixture.state.clear_trace();
    let specs_cross: [(usize, u32, u64, u32); 6] = [
        (0, 201, 10, 11),
        (1, 202, 110, 13),
        (0, 203, 210, 15),
        (1, 204, 310, 17),
        (0, 205, 410, 19),
        (1, 206, 510, 21),
    ];
    let gate_b = Gate::new(Some(specs_cross.len()));
    let _guard_b = GateGuard(vec![gate_b.clone()]);
    fixture
        .state
        .set_serial_read_gate(serial, Some(gate_b.clone()));

    let mut conn2 = RawClient::connect(fixture.addr);
    let mut replies2 = BTreeMap::new();
    for (idx, &(which, xid, off, len)) in specs_cross.iter().enumerate() {
        let (conn, replies) = if which == 0 {
            (&mut conn1, &mut replies1)
        } else {
            (&mut conn2, &mut replies2)
        };
        conn.send(&encode_read(xid, &file, off, len));
        if idx == 0 {
            assert!(gate_b.wait_entered(1, DEADLINE));
        } else {
            barrier_getattr(conn, &file, 500 + idx as u32, replies);
        }
    }
    assert_eq!(gate_b.entered(), 1);
    assert_eq!(fixture.state.read_count_for(serial), 1);
    assert_eq!(fixture.state.max_active_for(serial), 1);

    for step in 2..=specs_cross.len() {
        assert!(gate_b.release_one().is_some());
        assert!(gate_b.wait_entered(step, DEADLINE));
        assert_eq!(
            fixture.state.max_active_for(serial),
            1,
            "cross-conn step {step}: same-FH read_visit concurrency exceeded 1"
        );
    }
    assert!(gate_b.release_one().is_some());

    for &(which, xid, off, len) in &specs_cross {
        let (conn, replies) = if which == 0 {
            (&mut conn1, &mut replies1)
        } else {
            (&mut conn2, &mut replies2)
        };
        let reply = recv_exact_xid(conn, replies, xid);
        let (data, eof) = reply.decode_read().unwrap();
        let start = off as usize;
        assert_eq!(data, payload[start..start + len as usize]);
        assert!(!eof);
    }
    assert!(replies1.is_empty() && replies2.is_empty());
    assert_eq!(
        fixture.state.reads_for(serial),
        specs_cross
            .iter()
            .map(|&(_, _, off, len)| (off, len))
            .collect::<Vec<_>>()
    );
    assert_eq!(fixture.state.max_active_for(serial), 1);

    drop(conn2);
    drop(conn1);
    fixture.finish();
}

#[test]
fn deferred_same_fh_reads_do_not_block_other_fh_or_inline_metadata() {
    let fixture = Fixture::new("fh-deferred-nonblocking", |src| {
        fs::write(src.join("a.bin"), b"AAA-0123456789").unwrap();
        fs::write(src.join("b.bin"), b"BBB-9876543210").unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (fh_a, _) = setup.lookup(&fixture.root, b"a.bin").unwrap();
    let (fh_b, _) = setup.lookup(&fixture.root, b"b.bin").unwrap();
    drop(setup);

    let serial_a = probe_serial(fixture.addr, &fh_a, &fixture.state, 1);
    fixture.state.clear_trace();

    let gate_a = Gate::new(Some(3));
    let _guard_a = GateGuard(vec![gate_a.clone()]);
    fixture
        .state
        .set_serial_read_gate(serial_a, Some(gate_a.clone()));

    let mut conn1 = RawClient::connect(fixture.addr);
    let mut replies1 = BTreeMap::new();
    // Pause FH A #1, then enqueue #2 and #3 into deferred[fh_a].
    conn1.send(&encode_read(10, &fh_a, 0, 4));
    assert!(gate_a.wait_entered(1, DEADLINE));
    conn1.send_batch(&[encode_read(11, &fh_a, 4, 4), encode_read(12, &fh_a, 8, 6)]);
    barrier_getattr(&mut conn1, &fh_a, 13, &mut replies1);
    assert_eq!(gate_a.entered(), 1);
    assert_eq!(fixture.state.read_count_for(serial_a), 1);

    // Same connection (active == 3 > 0): FH B READ and inline metadata finish immediately.
    conn1.set_read_timeout(INLINE_WAIT);
    conn1.send_batch(&[
        encode_read(20, &fh_b, 0, 14),
        encode_getattr(21, &fh_b),
        encode_lookup(22, &fixture.root, b"b.bin"),
        encode_access(23, &fh_b, 0x01),
        encode_fsstat(24, &fixture.root),
    ]);
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 20)
            .decode_read()
            .unwrap(),
        (b"BBB-9876543210".to_vec(), true)
    );
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 21)
            .decode_getattr_size()
            .unwrap(),
        14
    );
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 22)
            .decode_lookup_handle()
            .unwrap(),
        fh_b
    );
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 23)
            .decode_access()
            .unwrap(),
        0x01
    );
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 24).nfs_status().0,
        OK
    );

    // Second connection: FH B READ and inline metadata on FH A also finish immediately.
    let mut conn2 = RawClient::connect(fixture.addr);
    conn2.set_read_timeout(INLINE_WAIT);
    conn2.send_batch(&[
        encode_read(30, &fh_b, 4, 10),
        encode_getattr(31, &fh_a),
        encode_lookup(32, &fixture.root, b"a.bin"),
        encode_access(33, &fh_a, 0x01),
    ]);
    let mut replies2 = BTreeMap::new();
    assert_eq!(
        recv_exact_xid(&mut conn2, &mut replies2, 30)
            .decode_read()
            .unwrap(),
        (b"9876543210".to_vec(), true)
    );
    assert_eq!(
        recv_exact_xid(&mut conn2, &mut replies2, 31)
            .decode_getattr_size()
            .unwrap(),
        14
    );
    assert_eq!(
        recv_exact_xid(&mut conn2, &mut replies2, 32)
            .decode_lookup_handle()
            .unwrap(),
        fh_a
    );
    assert_eq!(
        recv_exact_xid(&mut conn2, &mut replies2, 33)
            .decode_access()
            .unwrap(),
        0x01
    );
    assert!(replies2.is_empty());
    assert_eq!(
        gate_a.entered(),
        1,
        "FH A deferred READs must still be waiting behind READ #1"
    );

    // Release FH A and confirm all queued READs finish in FIFO order.
    gate_a.release_all();
    conn1.set_read_timeout(DEADLINE);
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 10)
            .decode_read()
            .unwrap(),
        (b"AAA-".to_vec(), false)
    );
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 11)
            .decode_read()
            .unwrap(),
        (b"0123".to_vec(), false)
    );
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 12)
            .decode_read()
            .unwrap(),
        (b"456789".to_vec(), true)
    );
    assert!(replies1.is_empty());
    assert_eq!(
        fixture.state.reads_for(serial_a),
        vec![(0, 4), (4, 4), (8, 6)]
    );
    assert_eq!(fixture.state.max_active_for(serial_a), 1);

    drop(conn2);
    drop(conn1);
    fixture.finish();
}

#[test]
fn same_fh_read_panic_advances_deferred_read_and_releases_lane() {
    let fixture = Fixture::new("fh-panic-recovery", |src| {
        fs::write(src.join("panic.bin"), b"0123456789ABCDEF").unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (file, _) = setup.lookup(&fixture.root, b"panic.bin").unwrap();
    drop(setup);

    let serial = probe_serial(fixture.addr, &file, &fixture.state, 1);
    fixture.state.clear_trace();

    let gate = Gate::new(Some(1));
    let _guard = GateGuard(vec![gate.clone()]);
    fixture
        .state
        .set_serial_read_gate(serial, Some(gate.clone()));
    fixture.state.set_panic_once(serial);

    let mut conn = RawClient::connect(fixture.addr);
    let mut replies = BTreeMap::new();
    // READ #1 enters read_visit and pauses before panicking.
    conn.send(&encode_read(10, &file, 0, 4));
    assert!(gate.wait_entered(1, DEADLINE));

    // Enqueue READ #2 into deferred[fh] before releasing READ #1 to panic.
    conn.send(&encode_read(11, &file, 4, 6));
    barrier_getattr(&mut conn, &file, 12, &mut replies);
    assert_eq!(gate.entered(), 1);
    assert_eq!(fixture.state.read_count_for(serial), 1);

    // Release READ #1: panics inside read_visit -> SYSTEM_ERR, FhLaneGuard unwinds
    // and promotes deferred READ #2 back to ready.
    gate.release_all();
    conn.set_read_timeout(DEADLINE);
    let r1 = recv_exact_xid(&mut conn, &mut replies, 10);
    assert_eq!(
        r1.accept, ACCEPT_SYSTEM_ERR,
        "panicking first READ must reply RPC SYSTEM_ERR"
    );
    let r2 = recv_exact_xid(&mut conn, &mut replies, 11);
    assert_eq!(
        r2.decode_read().unwrap(),
        (b"456789".to_vec(), false),
        "deferred second READ must still run after first READ panicked"
    );
    assert!(replies.is_empty());

    // Subsequent READs on the same and another connection must not stall on a leaked busy slot.
    conn.send(&encode_read(13, &file, 10, 6));
    assert_eq!(
        conn.recv().decode_read().unwrap(),
        (b"ABCDEF".to_vec(), true)
    );

    let mut conn2 = RawClient::connect(fixture.addr);
    conn2.send(&encode_read(20, &file, 0, 4));
    assert_eq!(
        conn2.recv().decode_read().unwrap(),
        (b"0123".to_vec(), false)
    );

    assert_eq!(fixture.state.max_active_for(serial), 1);
    drop(conn2);
    drop(conn);
    fixture.finish();
}

#[test]
fn same_fh_yields_after_lane_yield_after_so_ready_work_is_not_starved() {
    let workers = pool_size();
    let hot_payload = pattern_bytes(0x71E1_D032, 4096);
    let fixture = Fixture::new("fh-yield-after-32", |src| {
        for i in 0..(workers - 1) {
            fs::write(src.join(format!("sat_{i}")), b"sat").unwrap();
        }
        fs::write(src.join("hot.bin"), &hot_payload).unwrap();
        fs::write(src.join("other.bin"), b"OTHER-OK").unwrap();
        let dir = src.join("sub");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..4 {
            fs::write(dir.join(format!("d{i}")), b"v").unwrap();
        }
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let sat_handles: Vec<Vec<u8>> = (0..(workers - 1))
        .map(|i| {
            setup
                .lookup(&fixture.root, format!("sat_{i}").as_bytes())
                .unwrap()
                .0
        })
        .collect();
    let (hot, _) = setup.lookup(&fixture.root, b"hot.bin").unwrap();
    let (other, _) = setup.lookup(&fixture.root, b"other.bin").unwrap();
    let (sub, _) = setup.lookup(&fixture.root, b"sub").unwrap();
    drop(setup);

    let serial_hot = probe_serial(fixture.addr, &hot, &fixture.state, 1);
    let serial_other = probe_serial(fixture.addr, &other, &fixture.state, 2);
    fixture.state.clear_trace();

    // Occupy workers - 1 threads so exactly ONE worker remains to run hot.bin,
    // other.bin, and the pipelined READDIR.
    let sat_gate = Gate::new(Some(workers - 1));
    let hot_gate = Gate::new(Some(1));
    let _guard = GateGuard(vec![sat_gate.clone(), hot_gate.clone()]);
    fixture.state.reset_read_gate(Some(sat_gate.clone()));
    fixture
        .state
        .set_serial_read_gate(serial_hot, Some(hot_gate.clone()));
    let mut helper = saturate_workers(fixture.addr, &sat_handles, &sat_gate);
    // Clear the generic read_gate so only sat_* (already paused) and hot #1 block.
    fixture.state.reset_read_gate(None);

    // Total 40 READs on hot.bin (> LANE_YIELD_AFTER = 32), split across 2 connections
    // so neither hits MAX_INFLIGHT (32).
    let mut conn1 = RawClient::connect(fixture.addr);
    let mut replies1 = BTreeMap::new();
    let mut conn2 = RawClient::connect(fixture.addr);
    let mut replies2 = BTreeMap::new();

    conn1.send(&encode_read(1, &hot, 0, 16));
    assert!(hot_gate.wait_entered(1, DEADLINE));

    let mut batch1: Vec<Vec<u8>> = (2..=20u32)
        .map(|xid| encode_read(xid, &hot, (xid as u64 - 1) * 16, 16))
        .collect();
    batch1.push(encode_getattr(199, &hot));
    conn1.send_batch(&batch1);
    assert_eq!(
        recv_exact_xid(&mut conn1, &mut replies1, 199)
            .decode_getattr_size()
            .unwrap(),
        hot_payload.len() as u64
    );

    let mut batch2: Vec<Vec<u8>> = (21..=40u32)
        .map(|xid| encode_read(xid, &hot, (xid as u64 - 1) * 16, 16))
        .collect();
    batch2.push(encode_getattr(299, &hot));
    conn2.send_batch(&batch2);
    assert_eq!(
        recv_exact_xid(&mut conn2, &mut replies2, 299)
            .decode_getattr_size()
            .unwrap(),
        hot_payload.len() as u64
    );

    // Queue FH B READ and a pipelined READDIR into state.ready while all workers are busy.
    let mut conn3 = RawClient::connect(fixture.addr);
    let mut replies3 = BTreeMap::new();
    conn3.send_batch(&[encode_read(301, &other, 0, 8), encode_getattr(399, &other)]);
    assert_eq!(
        recv_exact_xid(&mut conn3, &mut replies3, 399)
            .decode_getattr_size()
            .unwrap(),
        8
    );

    let mut conn4 = RawClient::connect(fixture.addr);
    let mut replies4 = BTreeMap::new();
    conn4.send_batch(&[
        encode_readdir(401, &sub, 0, 0, 64 * 1024, false),
        encode_getattr(499, &other),
    ]);
    assert_eq!(
        recv_exact_xid(&mut conn4, &mut replies4, 499)
            .decode_getattr_size()
            .unwrap(),
        8
    );

    assert_eq!(fixture.state.read_count_for(serial_other), 0);
    assert_eq!(fixture.state.dir_calls.load(Ordering::Acquire), 0);

    // Release hot #1 while sat_* remain paused: the single active worker executes
    // hot #1..#32, yields after LANE_YIELD_AFTER (32), serves other.bin and READDIR,
    // and then finishes hot #33..#40.
    hot_gate.release_all();

    for xid in 1..=20u32 {
        let start = (xid as usize - 1) * 16;
        let reply = recv_exact_xid(&mut conn1, &mut replies1, xid);
        assert_eq!(
            reply.decode_read().unwrap(),
            (hot_payload[start..start + 16].to_vec(), false)
        );
    }
    for xid in 21..=40u32 {
        let start = (xid as usize - 1) * 16;
        let reply = recv_exact_xid(&mut conn2, &mut replies2, xid);
        assert_eq!(
            reply.decode_read().unwrap(),
            (hot_payload[start..start + 16].to_vec(), false)
        );
    }
    assert_eq!(
        recv_exact_xid(&mut conn3, &mut replies3, 301)
            .decode_read()
            .unwrap(),
        (b"OTHER-OK".to_vec(), true)
    );
    let names = recv_exact_xid(&mut conn4, &mut replies4, 401)
        .decode_readdir_names(false)
        .unwrap();
    assert!(names.contains(&b"d0".to_vec()) && names.contains(&b"d3".to_vec()));
    assert!(
        replies1.is_empty() && replies2.is_empty() && replies3.is_empty() && replies4.is_empty()
    );

    let events = fixture.state.events();
    let other_pos = events
        .iter()
        .position(|e| matches!(e, DispatchEvent::Read { serial, .. } if *serial == serial_other))
        .expect("other.bin READ missing from dispatch trace");
    let dir_pos = events
        .iter()
        .position(|e| matches!(e, DispatchEvent::Dir { .. }))
        .expect("pipelined READDIR missing from dispatch trace");
    let hot_before_other = events[..other_pos]
        .iter()
        .filter(|e| matches!(e, DispatchEvent::Read { serial, .. } if *serial == serial_hot))
        .count();
    let hot_after_other = events[other_pos + 1..]
        .iter()
        .filter(|e| matches!(e, DispatchEvent::Read { serial, .. } if *serial == serial_hot))
        .count();
    assert_eq!(
        hot_before_other, MAX_INFLIGHT,
        "expected hot.bin to yield after exactly LANE_YIELD_AFTER ({MAX_INFLIGHT}) consecutive reads"
    );
    assert_eq!(
        hot_after_other, 8,
        "expected remaining 8 hot.bin reads to run after yielding to ready queue"
    );
    let hot_before_dir = events[..dir_pos]
        .iter()
        .filter(|e| matches!(e, DispatchEvent::Read { serial, .. } if *serial == serial_hot))
        .count();
    assert_eq!(
        hot_before_dir, MAX_INFLIGHT,
        "expected pipelined READDIR to run ahead of hot.bin #33..#40"
    );
    assert_eq!(fixture.state.max_active_for(serial_hot), 1);

    sat_gate.release_all();
    helper.set_read_timeout(DEADLINE);
    for _ in 0..(workers - 1) {
        assert_eq!(
            helper.recv().decode_read().unwrap(),
            (b"sat".to_vec(), true)
        );
    }
    drop(conn4);
    drop(conn3);
    drop(conn2);
    drop(conn1);
    drop(helper);
    fixture.finish();
}

#[test]
fn malformed_or_wrong_length_handle_reads_return_error_without_poisoning_lanes() {
    let fixture = Fixture::new("fh-malformed-handles", |src| {
        fs::write(src.join("ok.bin"), b"LANE-HEALTHY").unwrap();
    });
    let mut setup = client::Client::connect(fixture.addr, UID, GID);
    let (valid_fh, _) = setup.lookup(&fixture.root, b"ok.bin").unwrap();
    drop(setup);

    let serial = probe_serial(fixture.addr, &valid_fh, &fixture.state, 1);
    fixture.state.clear_trace();

    let mut conn = RawClient::connect(fixture.addr);

    // Wrong-length handles (0, 12, 24, 26 bytes) -> NFS3ERR_BADHANDLE (10001).
    for (idx, bad_len) in [0usize, 12, 24, 26].into_iter().enumerate() {
        let xid = 10 + idx as u32;
        let fh = vec![0x42u8; bad_len];
        conn.send(&encode_read(xid, &fh, 0, 4));
        let reply = conn.recv();
        assert_eq!(reply.xid, xid);
        assert_eq!(
            reply.decode_read(),
            Err(BADHANDLE),
            "expected BADHANDLE for {bad_len}-byte handle"
        );
    }

    // Handle exceeding NFS3_FHSIZE (65 bytes) -> RPC GARBAGE_ARGS (4).
    conn.send(&encode_read(20, &[0x44u8; 65], 0, 4));
    let over = conn.recv();
    assert_eq!(over.xid, 20);
    assert_eq!(over.accept, ACCEPT_GARBAGE_ARGS);

    // XDR truncated handle (declared length 25, only 10 bytes present) -> GARBAGE_ARGS.
    let mut trunc_fh = Writer::new();
    trunc_fh.u32(25).fixed(&[0x55u8; 10]);
    conn.send(&encode_call(21, NFS, 6, trunc_fh.as_bytes()));
    let r_trunc_fh = conn.recv();
    assert_eq!(r_trunc_fh.xid, 21);
    assert_eq!(r_trunc_fh.accept, ACCEPT_GARBAGE_ARGS);

    // XDR truncated length field (empty args) -> GARBAGE_ARGS.
    conn.send(&encode_call(22, NFS, 6, &[]));
    let r_empty = conn.recv();
    assert_eq!(r_empty.xid, 22);
    assert_eq!(r_empty.accept, ACCEPT_GARBAGE_ARGS);

    // Truncated after a valid 25-byte handle (missing offset/count), queued behind a
    // paused legitimate READ on the same FH: peek_read_fh routes it onto the lane,
    // it replies GARBAGE_ARGS, and the lane releases cleanly.
    let gate = Gate::new(Some(1));
    let _guard = GateGuard(vec![gate.clone()]);
    fixture
        .state
        .set_serial_read_gate(serial, Some(gate.clone()));
    conn.send(&encode_read(30, &valid_fh, 0, 12));
    assert!(gate.wait_entered(1, DEADLINE));

    let mut trunc_after_fh = Writer::new();
    trunc_after_fh.opaque(&valid_fh);
    conn.send(&encode_call(31, NFS, 6, trunc_after_fh.as_bytes()));
    let mut replies = BTreeMap::new();
    barrier_getattr(&mut conn, &valid_fh, 32, &mut replies);

    gate.release_all();
    let valid_reply = recv_exact_xid(&mut conn, &mut replies, 30);
    assert_eq!(
        valid_reply.decode_read().unwrap(),
        (b"LANE-HEALTHY".to_vec(), true)
    );
    let trunc_reply = recv_exact_xid(&mut conn, &mut replies, 31);
    assert_eq!(trunc_reply.accept, ACCEPT_GARBAGE_ARGS);
    assert!(replies.is_empty());

    // Subsequent valid READs on the same connection and another connection succeed.
    conn.send(&encode_read(40, &valid_fh, 0, 12));
    assert_eq!(
        conn.recv().decode_read().unwrap(),
        (b"LANE-HEALTHY".to_vec(), true)
    );
    let mut conn2 = RawClient::connect(fixture.addr);
    conn2.send(&encode_read(41, &valid_fh, 5, 7));
    assert_eq!(
        conn2.recv().decode_read().unwrap(),
        (b"HEALTHY".to_vec(), true)
    );

    drop(conn2);
    drop(conn);
    fixture.finish();
}
