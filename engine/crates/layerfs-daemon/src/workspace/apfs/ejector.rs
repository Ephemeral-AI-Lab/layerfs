//! Daemon-owned asynchronous confirmed `DiskImages2` ejector and backing-file
//! unlinker (drained before new attaches, on `Drop`, and on `SIGTERM`).
use super::lazy_http::LazyHttpServer;
use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, Weak},
    time::Duration,
};

pub(crate) struct EjectJob {
    pub(crate) dev_node: String,
    pub(crate) force: bool,
    pub(crate) image_path: PathBuf,
    pub(crate) lazy_server: Option<Arc<LazyHttpServer>>,
}

#[derive(Default)]
struct EjectState {
    queue: VecDeque<EjectJob>,
    in_flight: usize,
    worker_alive: bool,
    closed: bool,
}

struct EjectorInner {
    state: Mutex<EjectState>,
    cv: Condvar,
    helper_wait: Duration,
}

impl EjectorInner {
    fn drain(&self, mark_closed: bool) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if mark_closed {
            state.closed = true;
        }
        while !state.queue.is_empty() || state.in_flight > 0 {
            let Ok(g) = self.cv.wait(state) else { return };
            state = g;
        }
    }
}

pub(crate) struct DiskEjector {
    inner: Arc<EjectorInner>,
    term_hook: Mutex<Option<u64>>,
}

impl DiskEjector {
    pub(crate) fn new(helper_wait: Duration) -> Self {
        Self {
            inner: Arc::new(EjectorInner {
                state: Mutex::new(EjectState::default()),
                cv: Condvar::new(),
                helper_wait,
            }),
            term_hook: Mutex::new(None),
        }
    }

    pub(crate) fn enqueue(&self, job: EjectJob) {
        if let Ok(mut slot) = self.term_hook.lock() {
            if slot.is_none() {
                let weak: Weak<EjectorInner> = Arc::downgrade(&self.inner);
                *slot = Some(layerfs_os::process::register_term_cleanup(Box::new(
                    move || {
                        if let Some(inner) = weak.upgrade() {
                            inner.drain(true);
                        }
                    },
                )));
            }
        }
        let spawn = {
            let Ok(mut state) = self.inner.state.lock() else {
                run_eject_job(job, self.inner.helper_wait);
                return;
            };
            if state.closed {
                drop(state);
                run_eject_job(job, self.inner.helper_wait);
                return;
            }
            state.queue.push_back(job);
            if state.worker_alive {
                self.inner.cv.notify_all();
                false
            } else {
                state.worker_alive = true;
                true
            }
        };
        if !spawn {
            return;
        }
        let inner = Arc::clone(&self.inner);
        if std::thread::Builder::new()
            .name("layerfs-apfs-eject".into())
            .spawn(move || worker_loop(inner))
            .is_err()
        {
            let pending = {
                let Ok(mut state) = self.inner.state.lock() else {
                    return;
                };
                state.worker_alive = false;
                let items: Vec<EjectJob> = state.queue.drain(..).collect();
                self.inner.cv.notify_all();
                items
            };
            for j in pending {
                run_eject_job(j, self.inner.helper_wait);
            }
        }
    }

    pub(crate) fn drain(&self) {
        self.inner.drain(false);
    }
}

impl Drop for DiskEjector {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.term_hook.lock() {
            if let Some(id) = slot.take() {
                layerfs_os::process::unregister_term_cleanup(id);
            }
        }
        self.inner.drain(true);
    }
}

fn worker_loop(inner: Arc<EjectorInner>) {
    loop {
        let job = {
            let Ok(mut state) = inner.state.lock() else {
                return;
            };
            match state.queue.pop_front() {
                Some(j) => {
                    state.in_flight += 1;
                    j
                }
                None => {
                    state.worker_alive = false;
                    inner.cv.notify_all();
                    return;
                }
            }
        };
        run_eject_job(job, inner.helper_wait);
        if let Ok(mut state) = inner.state.lock() {
            state.in_flight = state.in_flight.saturating_sub(1);
            inner.cv.notify_all();
        }
    }
}

fn run_eject_job(job: EjectJob, helper_wait: Duration) {
    if !job.dev_node.is_empty() {
        let _ = layerfs_os::process::detach_disk(&job.dev_node, job.force, helper_wait);
    }
    if let Some(srv) = job.lazy_server {
        srv.stop();
    }
    if !job.image_path.as_os_str().is_empty() {
        let _ = fs::remove_file(&job.image_path);
    }
}
