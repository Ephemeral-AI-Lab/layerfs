//! Bounded asynchronous read-path prefetch pool for remote PostgreSQL Stores (#384).
//!
//! Spawns a small fixed pool of read-only background worker threads (lazily on
//! first hint) over `ReaderFactory`, sharing the Store's `CanonicalCache` with
//! single-flight deduplication and strict memory/queue caps. Never blocks FUSE
//! threads, never alters foreground error custody, and cancels cleanly on stop.
use crate::store::{ReaderFactory, StoreReader};
use layerfs_content::{
    file::mapping::{decode_node_with_context, ExtentNode},
    filesystem::{
        tree::{
            directory::read::{list_after, DirectoryReadWork},
            inode::{lookup_many, InodeReadWork, InodeTable},
        },
        DirectoryRoot, FilesystemRead, FilesystemRootId,
    },
    object::inode_leaf::InodeKind,
    AuthenticatedObjects, ContentError, ContentResult, FileView, ObjectId,
};
use layerfs_storage::KeptReads;
use layerfs_vfs::{BackgroundPrefetch, CanonicalCache};
use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::JoinHandle,
};

/// Default background read-only PG prefetch worker count.
const DEFAULT_WORKERS: usize = 2;
/// Hard ceiling on background PG prefetch workers per Store.
const MAX_WORKERS: usize = 4;
/// Bounded hint queue capacity; excess hints are dropped silently (non-blocking).
const QUEUE_CAPACITY: usize = 32;
/// Maximum objects fetched in one background PG batch (~4 MiB at 64 KiB chunks).
const MAX_BATCH_IDS: usize = 64;
/// Maximum total chunks prefetched per file-chunk job (8 MiB at 64 KiB chunks).
const MAX_FILE_CHUNKS: usize = 128;
/// Warm-tree metadata prefetch bounds (root + up to 8 top-level directories).
const WARM_TREE_DIRS: usize = 8;
const WARM_TREE_ENTRIES: usize = 64;
const WARM_TREE_BYTES: usize = 64 * 1024;
const WARM_TREE_SERIALS: usize = 128;

enum PrefetchJob {
    Objects(Vec<ObjectId>),
    FileChunks { root: ObjectId, logical_len: u64 },
    WarmTree { root: FilesystemRootId },
}

struct FlightGuard {
    cache: Arc<CanonicalCache>,
    ids: Vec<ObjectId>,
}
impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.cache.finish_prefetch(&self.ids);
    }
}

pub(crate) struct StorePrefetcher {
    factory: ReaderFactory,
    cache: Arc<CanonicalCache>,
    worker_count: usize,
    warm_tree: bool,
    stopped: Arc<AtomicBool>,
    started: AtomicBool,
    start_lock: Mutex<()>,
    tx: Mutex<Option<mpsc::SyncSender<PrefetchJob>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl StorePrefetcher {
    /// Creates a prefetcher when enabled for a batched PostgreSQL Store.
    /// `LAYERFS_PG_PREFETCH_WORKERS=0` disables it cleanly for ablation.
    pub(crate) fn new(factory: ReaderFactory, cache: Arc<CanonicalCache>) -> Option<Arc<Self>> {
        let worker_count = std::env::var("LAYERFS_PG_PREFETCH_WORKERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_WORKERS)
            .min(MAX_WORKERS);
        if worker_count == 0 {
            return None;
        }
        // Opt-in warm-tree metadata prefetch at mount (`LAYERFS_PG_WARM_TREE=1`),
        // disabled by default to avoid extra cold-mount connections on low-read workloads.
        let warm_tree = std::env::var("LAYERFS_PG_WARM_TREE")
            .ok()
            .is_some_and(|v| v == "1" || v == "true");
        Some(Arc::new(Self {
            factory,
            cache,
            worker_count,
            warm_tree,
            stopped: Arc::new(AtomicBool::new(false)),
            started: AtomicBool::new(false),
            start_lock: Mutex::new(()),
            tx: Mutex::new(None),
            workers: Mutex::new(Vec::new()),
        }))
    }

    fn ensure_started(&self) {
        if self.started.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            return;
        }
        let Ok(_guard) = self.start_lock.lock() else {
            return;
        };
        if self.started.load(Ordering::Relaxed) || self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let (tx, rx) = mpsc::sync_channel::<PrefetchJob>(QUEUE_CAPACITY);
        let shared_rx = Arc::new(Mutex::new(rx));
        let mut handles = Vec::with_capacity(self.worker_count);
        for idx in 0..self.worker_count {
            let rx = shared_rx.clone();
            let factory = self.factory.clone();
            let cache = self.cache.clone();
            let stopped = self.stopped.clone();
            let builder = std::thread::Builder::new().name(format!("layerfs-pg-prefetch-{idx}"));
            if let Ok(handle) = builder.spawn(move || {
                worker_loop(10_000 + idx, rx, factory, cache, stopped);
            }) {
                handles.push(handle);
            }
        }
        if handles.is_empty() {
            return;
        }
        if let Ok(mut slot) = self.tx.lock() {
            *slot = Some(tx);
        }
        if let Ok(mut w) = self.workers.lock() {
            *w = handles;
        }
        self.started.store(true, Ordering::Release);
    }

    fn enqueue(&self, job: PrefetchJob) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        self.ensure_started();
        if let Ok(slot) = self.tx.lock() {
            if let Some(tx) = slot.as_ref() {
                let _ = tx.try_send(job);
            }
        }
    }

    /// Cancels queued work and stops worker threads without blocking FUSE.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(mut slot) = self.tx.lock() {
            slot.take();
        }
    }
}

impl Drop for StorePrefetcher {
    fn drop(&mut self) {
        self.stop();
        if let Ok(mut workers) = self.workers.lock() {
            for handle in workers.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

impl BackgroundPrefetch for StorePrefetcher {
    fn prefetch_objects(&self, ids: Vec<ObjectId>) {
        if !ids.is_empty() {
            self.enqueue(PrefetchJob::Objects(ids));
        }
    }

    fn prefetch_file_chunks(&self, root: ObjectId, logical_len: u64) {
        if logical_len > 0 {
            self.enqueue(PrefetchJob::FileChunks { root, logical_len });
        }
    }

    fn prefetch_warm_tree(&self, root: FilesystemRootId) {
        if self.warm_tree {
            self.enqueue(PrefetchJob::WarmTree { root });
        }
    }
}

struct WorkerState {
    reader_id: usize,
    factory: ReaderFactory,
    cache: Arc<CanonicalCache>,
    stopped: Arc<AtomicBool>,
    reader: Option<StoreReader>,
    kept: KeptReads,
}

impl WorkerState {
    fn ensure_reader(&mut self) -> Option<&StoreReader> {
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        if self.reader.is_none() {
            match (self.factory)(self.reader_id) {
                Ok(r) => self.reader = Some(r),
                Err(_) => return None,
            }
        }
        self.reader.as_ref()
    }

    fn fetch_batch(&mut self, ids: Vec<ObjectId>) {
        if self.stopped.load(Ordering::Acquire) || ids.is_empty() {
            return;
        }
        // Ensure the worker's PG connection is already open BEFORE claiming
        // IDs in `in_flight`, so foreground FUSE reads never wait behind a
        // cold TCP/PG handshake at elevated RTT (#384).
        if self.ensure_reader().is_none() {
            return;
        }
        let claimed = self.cache.claim_prefetch(ids);
        if claimed.is_empty() {
            return;
        }
        let _guard = FlightGuard {
            cache: self.cache.clone(),
            ids: claimed.clone(),
        };
        let Some(reader) = self.reader.as_ref() else {
            return;
        };
        let result = reader.storage.read_each_kept(&mut self.kept, &claimed);
        if result.is_err() || self.kept.retained_bytes() > KeptReads::ORDINARY_BYTES {
            self.kept = KeptReads::new();
        }
        let Ok(rows) = result else {
            // Connection may have dropped; reopen lazily on next job.
            self.reader = None;
            return;
        };
        let mut admitted = Vec::with_capacity(rows.len());
        for (id, row) in claimed.into_iter().zip(rows) {
            if let Ok(bytes) = row {
                admitted.push((id, bytes));
            }
        }
        self.cache.admit_prefetched(admitted);
    }

    fn get_or_fetch_one(&mut self, id: ObjectId) -> Option<Vec<u8>> {
        if let Some(bytes) = self.cache.get_cached(id) {
            return Some(bytes);
        }
        self.fetch_batch(vec![id]);
        self.cache.get_cached(id)
    }

    fn run_file_chunks(&mut self, root: ObjectId, _logical_len: u64) {
        let Some(root_bytes) = self.get_or_fetch_one(root) else {
            return;
        };
        let Ok(file) = FileView::from_canonical(root, root_bytes) else {
            return;
        };
        let Ok(Some(state)) = file.file_state() else {
            return;
        };

        let mut level = vec![(state.mapping_root, true, state.tree_level)];
        let mut chunks = Vec::new();
        let mut seen = BTreeSet::new();

        while !level.is_empty() && !self.stopped.load(Ordering::Acquire) {
            let missing_pages: Vec<ObjectId> = level
                .iter()
                .map(|(id, _, _)| *id)
                .filter(|id| !self.cache.contains(*id))
                .collect();
            if !missing_pages.is_empty() {
                self.fetch_batch(missing_pages);
            }
            let mut next_level = Vec::new();
            for (page_id, is_root, expected_level) in level {
                let Some(page_bytes) = self.cache.get_cached(page_id) else {
                    continue;
                };
                let Ok(node) = decode_node_with_context(&page_bytes, is_root) else {
                    continue;
                };
                if node.level() != expected_level {
                    continue;
                }
                match node {
                    ExtentNode::Leaf { extents, .. } => {
                        for extent in extents {
                            let cid = extent.payload_object_id();
                            if !self.cache.contains(cid) && seen.insert(cid) {
                                chunks.push(cid);
                                if chunks.len() >= MAX_FILE_CHUNKS {
                                    break;
                                }
                            }
                        }
                    }
                    ExtentNode::Branch { children, .. } => {
                        let Some(child_level) = expected_level.checked_sub(1) else {
                            continue;
                        };
                        for child in children {
                            next_level.push((child.child_object_id, false, child_level));
                        }
                    }
                }
                if chunks.len() >= MAX_FILE_CHUNKS {
                    break;
                }
            }
            if chunks.len() >= MAX_FILE_CHUNKS {
                break;
            }
            level = next_level;
        }

        for batch in chunks.chunks(MAX_BATCH_IDS) {
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            self.fetch_batch(batch.to_vec());
        }
    }

    fn run_warm_tree(&mut self, root_id: FilesystemRootId) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let adapter = WorkerAuthObjects {
            state: Mutex::new(self),
        };
        let Ok(fs) = FilesystemRead::new(&adapter, root_id) else {
            return;
        };
        let root = fs.root();
        let table = InodeTable {
            root: root.inode_table(),
            root_serial: root.root_inode().serial(),
        };
        let Ok(Some(root_inode)) = lookup_many(
            &adapter,
            table,
            &[root.root_inode().serial()],
            &mut InodeReadWork::default(),
        )
        .map(|mut v| v.pop().flatten()) else {
            return;
        };
        if root_inode.kind != InodeKind::Directory {
            return;
        }
        let Ok(top) = list_after(
            &adapter,
            DirectoryRoot(root_inode.content_root),
            None,
            WARM_TREE_ENTRIES,
            WARM_TREE_BYTES,
            &mut DirectoryReadWork::default(),
        ) else {
            return;
        };
        let top_serials: Vec<u64> = top
            .entries
            .iter()
            .take(WARM_TREE_SERIALS)
            .map(|(_, s)| *s)
            .collect();
        let Ok(top_values) =
            lookup_many(&adapter, table, &top_serials, &mut InodeReadWork::default())
        else {
            return;
        };
        let mut child_dirs = Vec::new();
        let mut eager_objects = Vec::new();
        for value in top_values.into_iter().flatten() {
            if let Some(mroot) = value.metadata_root.root() {
                eager_objects.push(mroot);
            }
            if value.kind == InodeKind::Directory && child_dirs.len() < WARM_TREE_DIRS {
                child_dirs.push(DirectoryRoot(value.content_root));
                eager_objects.push(value.content_root);
            } else if value.kind == InodeKind::RegularFile
                && eager_objects.len() < WARM_TREE_SERIALS
            {
                eager_objects.push(value.content_root);
            }
        }
        // Fetch all child directory roots + top-level file roots/metadata in ONE PG batch!
        if !eager_objects.is_empty() {
            let _ = adapter.read_canonical_batch(&eager_objects);
        }
        let mut child_serials = Vec::new();
        for dir in child_dirs {
            if let Ok(page) = list_after(
                &adapter,
                dir,
                None,
                WARM_TREE_ENTRIES,
                WARM_TREE_BYTES,
                &mut DirectoryReadWork::default(),
            ) {
                for (_, serial) in page.entries {
                    if child_serials.len() < WARM_TREE_SERIALS {
                        child_serials.push(serial);
                    }
                }
            }
        }
        if !child_serials.is_empty() {
            if let Ok(child_values) = lookup_many(
                &adapter,
                table,
                &child_serials,
                &mut InodeReadWork::default(),
            ) {
                let mut child_objs = Vec::new();
                for value in child_values.into_iter().flatten() {
                    if let Some(mroot) = value.metadata_root.root() {
                        child_objs.push(mroot);
                    }
                    if value.kind == InodeKind::RegularFile && child_objs.len() < MAX_BATCH_IDS * 2
                    {
                        child_objs.push(value.content_root);
                    }
                }
                for batch in child_objs.chunks(MAX_BATCH_IDS) {
                    if let Ok(mut guard) = adapter.state.lock() {
                        if guard.stopped.load(Ordering::Acquire) {
                            break;
                        }
                        guard.fetch_batch(batch.to_vec());
                    }
                }
            }
        }
    }
}

struct WorkerAuthObjects<'a> {
    state: Mutex<&'a mut WorkerState>,
}

impl AuthenticatedObjects for WorkerAuthObjects<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| ContentError::ProviderFailure {
                what: "prefetch worker",
            })?;
        let missing: Vec<ObjectId> = ids
            .iter()
            .copied()
            .filter(|id| !guard.cache.contains(*id))
            .collect();
        if !missing.is_empty() {
            guard.fetch_batch(missing);
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let bytes = guard
                .cache
                .get_cached(*id)
                .ok_or(ContentError::MissingObject)?;
            out.push(bytes);
        }
        Ok(out)
    }
}

fn worker_loop(
    reader_id: usize,
    rx: Arc<Mutex<mpsc::Receiver<PrefetchJob>>>,
    factory: ReaderFactory,
    cache: Arc<CanonicalCache>,
    stopped: Arc<AtomicBool>,
) {
    let mut state = WorkerState {
        reader_id,
        factory,
        cache,
        stopped: stopped.clone(),
        reader: None,
        kept: KeptReads::new(),
    };
    while !stopped.load(Ordering::Acquire) {
        let job = {
            let Ok(lock) = rx.lock() else {
                break;
            };
            match lock.recv() {
                Ok(job) => job,
                Err(_) => break,
            }
        };
        if stopped.load(Ordering::Acquire) {
            break;
        }
        match job {
            PrefetchJob::Objects(ids) => {
                for batch in ids.chunks(MAX_BATCH_IDS) {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    state.fetch_batch(batch.to_vec());
                }
            }
            PrefetchJob::FileChunks { root, logical_len } => {
                state.run_file_chunks(root, logical_len);
            }
            PrefetchJob::WarmTree { root } => {
                state.run_warm_tree(root);
            }
        }
    }
}
