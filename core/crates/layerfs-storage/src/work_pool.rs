//! Bounded macOS worker pool for parallel independent record decoding, FULL
//! payload pre-encoding and pack SHA-256 sealing.
//!
//! Workers exit automatically after a short idle window so idle daemons hold no
//! extra threads or codec arenas. All parallel operations preserve deterministic
//! output order and exact error/counter semantics.

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use layerfs_content::FinalizedObject;

use crate::encoding::{
    codec::{CompressionWorkspace, DecompressionWorkspace},
    delta::select::prepare_full,
    EncodedRecord, GroupSlice,
};
use crate::error::{StorageError, StorageResult};
use crate::location::{ObjectLocation, PackDomain};
use crate::pack::layout::{GroupView, PackHeader};
use crate::policy::StorageCapacities;
use crate::port::PublishedPack;
use crate::save::SaveProfile;

const IDLE_EXIT: Duration = Duration::from_secs(5);

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Queue {
    jobs: VecDeque<Job>,
    live: usize,
    idle: usize,
}

struct Pool {
    state: Mutex<Queue>,
    cond: Condvar,
    max_workers: usize,
}

impl Pool {
    fn global() -> &'static Self {
        static POOL: OnceLock<Pool> = OnceLock::new();
        POOL.get_or_init(|| {
            let max_workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(2, 6);
            Self {
                state: Mutex::new(Queue {
                    jobs: VecDeque::new(),
                    live: 0,
                    idle: 0,
                }),
                cond: Condvar::new(),
                max_workers,
            }
        })
    }

    fn submit(&'static self, job: Job) -> Result<(), Job> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let need_worker = state.idle == 0 && state.live < self.max_workers;
        if need_worker {
            let id = state.live;
            state.live += 1;
            drop(state);
            let spawned = std::thread::Builder::new()
                .name(format!("layerfs-storage-work-{id}"))
                .spawn(move || self.worker_loop());
            state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if spawned.is_err() {
                state.live = state.live.saturating_sub(1);
                if state.live == 0 {
                    return Err(job);
                }
            }
        }
        state.jobs.push_back(job);
        self.cond.notify_one();
        Ok(())
    }

    fn worker_loop(&'static self) {
        struct LiveGuard(&'static Pool);
        impl Drop for LiveGuard {
            fn drop(&mut self) {
                let mut state = self
                    .0
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                state.live = state.live.saturating_sub(1);
            }
        }
        let _guard = LiveGuard(self);
        loop {
            let job = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                loop {
                    if let Some(job) = state.jobs.pop_front() {
                        break Some(job);
                    }
                    state.idle += 1;
                    let (next, timed) = self
                        .cond
                        .wait_timeout(state, IDLE_EXIT)
                        .unwrap_or_else(|poison| poison.into_inner());
                    state = next;
                    state.idle = state.idle.saturating_sub(1);
                    if let Some(job) = state.jobs.pop_front() {
                        break Some(job);
                    }
                    if timed.timed_out() {
                        break None;
                    }
                }
            };
            match job {
                Some(job) => job(),
                None => return,
            }
        }
    }
}

fn map_chunks<T, R, F>(items: Vec<T>, min_per_worker: usize, run_chunk: F) -> StorageResult<Vec<R>>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(Vec<T>) -> Vec<R> + Send + Sync + 'static,
{
    let pool = Pool::global();
    let workers = pool
        .max_workers
        .min(items.len() / min_per_worker.max(1))
        .max(1);
    if workers <= 1 {
        return Ok(run_chunk(items));
    }
    let chunk_size = items.len().div_ceil(workers);
    let mut iter = items.into_iter();
    let mut parts: Vec<Vec<T>> = Vec::with_capacity(workers);
    loop {
        let part: Vec<T> = iter.by_ref().take(chunk_size).collect();
        if part.is_empty() {
            break;
        }
        parts.push(part);
    }
    let total_parts = parts.len();
    if total_parts <= 1 {
        return Ok(run_chunk(parts.pop().unwrap_or_default()));
    }
    let run_chunk = Arc::new(run_chunk);
    let mut parts_iter = parts.into_iter().enumerate();
    let first = parts_iter.next().expect("at least two parts").1;
    let (tx, rx) = mpsc::sync_channel::<(usize, Vec<R>)>(total_parts - 1);
    let mut inline_fallback = Vec::new();
    for (idx, part) in parts_iter {
        let tx_clone = tx.clone();
        let f = run_chunk.clone();
        let job: Job = Box::new(move || {
            let res = f(part);
            let _ = tx_clone.send((idx, res));
        });
        if let Err(job) = pool.submit(job) {
            inline_fallback.push(job);
        }
    }
    drop(tx);
    let first_res = run_chunk(first);
    for job in inline_fallback {
        job();
    }
    let mut ordered: Vec<Option<Vec<R>>> = (0..total_parts).map(|_| None).collect();
    ordered[0] = Some(first_res);
    for _ in 1..total_parts {
        match rx.recv() {
            Ok((idx, res)) => ordered[idx] = Some(res),
            Err(_) => return Err(StorageError::Integrity("storage worker pool terminated")),
        }
    }
    let mut out = Vec::with_capacity(total_parts * chunk_size);
    for slot in ordered {
        out.extend(slot.ok_or(StorageError::Integrity("storage worker result missing"))?);
    }
    Ok(out)
}

/// Owned reference to one cached pack group for zero-copy parallel decoding.
pub(crate) struct OwnedGroup {
    pub(crate) header: PackHeader,
    pub(crate) view: GroupView,
    pub(crate) body: Arc<Vec<u8>>,
    pub(crate) is_unit: bool,
}

impl OwnedGroup {
    fn as_slice(&self) -> Option<GroupSlice<'_>> {
        let bytes = if self.is_unit {
            self.body.as_slice()
        } else {
            self.body.get(self.view.start..self.view.end)?
        };
        Some(GroupSlice {
            header: self.header,
            view: self.view,
            bytes,
        })
    }
}

/// Decodes a batch of independent FULL/STORED records in parallel using
/// thread-local decode workspaces.
pub(crate) fn decode_independent_batch(
    tasks: Vec<(ObjectLocation, OwnedGroup)>,
    capacities: StorageCapacities,
) -> StorageResult<Vec<Option<Vec<u8>>>> {
    thread_local! {
        static TL_DECODE: std::cell::RefCell<Option<DecompressionWorkspace>> =
            const { std::cell::RefCell::new(None) };
    }
    map_chunks(tasks, 4, move |slice| {
        TL_DECODE.with(|cell| {
            let mut ws = cell.borrow_mut();
            slice
                .into_iter()
                .map(|(root, owned)| {
                    let selected = owned.as_slice()?;
                    crate::encoding::decode_independent_record(
                        selected,
                        &root,
                        &capacities,
                        &mut ws,
                    )
                    .ok()
                    .flatten()
                })
                .collect()
        })
    })
}

/// Seals a batch of assembled packs (SHA-256) in parallel.
pub(crate) fn seal_packs(
    packs: Vec<(i64, PackDomain, Arc<Vec<u8>>)>,
) -> StorageResult<Vec<PublishedPack>> {
    map_chunks(packs, 1, |slice| {
        slice
            .into_iter()
            .map(|(pack_id, domain, body)| PublishedPack::seal(pack_id, domain, body))
            .collect()
    })
}

pub(crate) type PrecomputedFull = (StorageResult<EncodedRecord>, SaveProfile);
pub(crate) type PreparedFullItem = (
    usize,
    FinalizedObject,
    StorageResult<EncodedRecord>,
    SaveProfile,
);

/// Pre-encodes FULL representations for independent new payload objects in
/// parallel, returning each object alongside its prepared record and profile.
pub(crate) fn prepare_full_batch(
    items: Vec<(usize, FinalizedObject)>,
    capacities: StorageCapacities,
) -> StorageResult<Vec<PreparedFullItem>> {
    thread_local! {
        static TL_ENCODE: std::cell::RefCell<Option<CompressionWorkspace>> =
            const { std::cell::RefCell::new(None) };
    }
    map_chunks(items, 4, move |slice| {
        TL_ENCODE.with(|cell| {
            let mut slot = cell.borrow_mut();
            slice
                .into_iter()
                .map(|(idx, object)| {
                    let mut profile = SaveProfile::default();
                    let res = match slot.as_mut() {
                        Some(ws) => prepare_full(
                            object.canonical(),
                            object.role(),
                            &capacities,
                            ws,
                            &mut profile,
                        ),
                        None => match CompressionWorkspace::new() {
                            Ok(ws) => {
                                let ws = slot.insert(ws);
                                prepare_full(
                                    object.canonical(),
                                    object.role(),
                                    &capacities,
                                    ws,
                                    &mut profile,
                                )
                            }
                            Err(err) => Err(err),
                        },
                    };
                    (idx, object, res, profile)
                })
                .collect()
        })
    })
}
