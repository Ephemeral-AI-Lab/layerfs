//! Bounded macOS worker pool for parallel chunk encoding and BLAKE3 hashing.
//!
//! Used inside streaming file construction when no predecessor base is offered,
//! keeping deterministic child-before-parent emission order and bounded memory.

#[cfg(target_os = "macos")]
use crate::error::{ContentError, ContentResult};
#[cfg(target_os = "macos")]
use crate::file::mapping::codec::encode_chunk_object;
#[cfg(target_os = "macos")]
use crate::object::{FinalizedObject, ObjectRole};

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{mpsc, Condvar, Mutex, OnceLock};
    use std::time::Duration;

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
                    .name(format!("layerfs-chunk-hash-{id}"))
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

    fn finalize_slice(chunks: Vec<Vec<u8>>) -> Vec<ContentResult<(FinalizedObject, u32)>> {
        chunks
            .into_iter()
            .map(|raw| {
                let len = u32::try_from(raw.len()).map_err(|_| ContentError::LengthOverflow)?;
                let canonical = encode_chunk_object(&raw)?;
                let object = FinalizedObject::new(ObjectRole::Chunk, canonical)?;
                Ok((object, len))
            })
            .collect()
    }

    /// Encodes and BLAKE3-hashes a batch of raw chunks in parallel while
    /// preserving their exact input order.
    pub(crate) fn finalize_chunks(
        chunks: Vec<Vec<u8>>,
    ) -> ContentResult<Vec<(FinalizedObject, u32)>> {
        if chunks.len() < 8 {
            return finalize_slice(chunks).into_iter().collect();
        }
        let pool = Pool::global();
        let workers = pool.max_workers.min(chunks.len() / 2).max(1);
        if workers <= 1 {
            return finalize_slice(chunks).into_iter().collect();
        }
        let chunk_size = chunks.len().div_ceil(workers);
        let mut iter = chunks.into_iter();
        let mut slices: Vec<Vec<Vec<u8>>> = Vec::with_capacity(workers);
        loop {
            let part: Vec<Vec<u8>> = iter.by_ref().take(chunk_size).collect();
            if part.is_empty() {
                break;
            }
            slices.push(part);
        }
        let total_parts = slices.len();
        if total_parts <= 1 {
            return finalize_slice(slices.pop().unwrap_or_default())
                .into_iter()
                .collect();
        }
        let mut parts_iter = slices.into_iter().enumerate();
        let first = parts_iter.next().expect("at least two parts").1;
        let (tx, rx) = mpsc::sync_channel::<(usize, Vec<ContentResult<(FinalizedObject, u32)>>)>(
            total_parts - 1,
        );
        let mut inline_fallback = Vec::new();
        for (idx, part) in parts_iter {
            let tx_clone = tx.clone();
            let job: Job = Box::new(move || {
                let res = finalize_slice(part);
                let _ = tx_clone.send((idx, res));
            });
            if let Err(job) = pool.submit(job) {
                inline_fallback.push(job);
            }
        }
        drop(tx);
        let first_res = finalize_slice(first);
        for job in inline_fallback {
            job();
        }
        type SliceOut = Vec<ContentResult<(FinalizedObject, u32)>>;
        let mut ordered: Vec<Option<SliceOut>> = (0..total_parts).map(|_| None).collect();
        ordered[0] = Some(first_res);
        for _ in 1..total_parts {
            match rx.recv() {
                Ok((idx, res)) => ordered[idx] = Some(res),
                Err(_) => return Err(ContentError::Io),
            }
        }
        let mut out = Vec::with_capacity(total_parts * chunk_size);
        for slot in ordered {
            for item in slot.ok_or(ContentError::Io)? {
                out.push(item?);
            }
        }
        Ok(out)
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos::finalize_chunks;
