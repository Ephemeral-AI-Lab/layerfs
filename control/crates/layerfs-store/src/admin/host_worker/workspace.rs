//! Host worker's Workspace handle (`ws.sock`) and Store handle split so
//! `layerfs-api` drives guest-framed Workspace connections with zero callbacks
//! into `layerfs-store` (#381).
use super::server::{
    log, record_startup_panics, release_startup_lock, Activity, HostServer, CONTROL, ORDINARY,
    POSTGRES, WRITES,
};
use crate::Result;
use layerfs_home::reply::outcome::{failed, unavailable};
use layerfs_machine::route::{record_worker_start_failure, HostHello, HostPaths};
use layerfs_protocol::sdk::SdkRefusal;
use nix::poll::{poll, PollFd, PollFlags};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Active host Workspace request guard: holds the worker open against idle
/// exit and drain until dropped.
pub struct WorkspaceGuard {
    server: Arc<HostServer>,
    answered: bool,
}

impl WorkspaceGuard {
    /// Records that this request produced a protocol answer.
    pub fn mark_answered(&mut self) {
        self.answered = true;
    }
}

struct PendingGuard<'a> {
    server: &'a Arc<HostServer>,
    active: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut activity = self.server.lock();
            activity.workspace_pending -= 1;
            drop(activity);
            self.server.notify();
        }
    }
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        let notify_done = {
            let mut activity = self.server.lock();
            activity.workspace -= 1;
            if self.answered {
                activity.last_call = Instant::now();
                activity.answered += 1;
            }
            activity.workspace == 0
        };
        if notify_done {
            self.server.workspace_done.notify_all();
        }
        self.server.notify();
    }
}

/// Host worker's Store-side endpoints, owned by the Store serve loop.
pub struct HostHandle {
    paths: HostPaths,
    guard: layerfs_machine::route::HostGuard,
    listeners: [UnixListener; 3],
    ws_poll: Arc<UnixListener>,
    wake_read: Option<UnixStream>,
    server: Arc<HostServer>,
}

/// Host worker's Workspace endpoint (`ws.sock`), owned by `layerfs-api`'s
/// guest-style accept loop with zero callbacks into `layerfs-store`.
pub struct HostWorkspace {
    /// The authenticated hello sent on `ws.sock`.
    pub hello: HostHello,
    /// The real home this worker serves.
    pub home: PathBuf,
    /// The home's stable ID.
    pub home_id: String,
    ws_listener: Arc<UnixListener>,
    ws_stop: UnixStream,
    server: Arc<HostServer>,
}

impl HostWorkspace {
    /// Waits for and admits the next `ws.sock` connection, or `Ok(None)` once draining.
    pub fn wait_next(&self) -> io::Result<Option<(UnixStream, WorkspaceGuard)>> {
        let mut limited = layerfs_machine::route::accept::Limited {
            every: Duration::from_secs(10),
            kinds: Vec::new(),
        };
        loop {
            if self.server.lock().draining {
                return Ok(None);
            }
            let mut ready = [
                PollFd::new(self.ws_stop.as_fd(), PollFlags::POLLIN),
                PollFd::new(self.ws_listener.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut ready, nix::poll::PollTimeout::NONE) {
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(error) => {
                    let error = io::Error::from(error);
                    let Some(kind) = layerfs_machine::route::accept::passing(&error) else {
                        return Err(error);
                    };
                    if limited.due(kind).is_some() {
                        log(&format!("workspace poll failed ({kind}): {error}"));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            }
            let events = ready.map(|fd| fd.revents().unwrap_or_else(PollFlags::empty));
            if events[0].intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR) {
                let mut buf = [0u8; 64];
                let _ = (&self.ws_stop).read(&mut buf);
                if self.server.lock().draining {
                    return Ok(None);
                }
            }
            if events[1].intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL) {
                return if self.server.lock().draining {
                    Ok(None)
                } else {
                    Err(io::Error::other(
                        "the host worker Workspace listener failed",
                    ))
                };
            }
            if events[1].contains(PollFlags::POLLIN) {
                let mut pending = {
                    let mut activity = self.server.lock();
                    if activity.draining {
                        return Ok(None);
                    }
                    activity.workspace_pending += 1;
                    PendingGuard {
                        server: &self.server,
                        active: true,
                    }
                };
                match self.ws_listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false)?;
                        let mut activity = self.server.lock();
                        if activity.draining {
                            drop(stream);
                            return Ok(None);
                        }
                        activity.workspace_pending -= 1;
                        pending.active = false;
                        activity.workspace += 1;
                        return Ok(Some((
                            stream,
                            WorkspaceGuard {
                                server: self.server.clone(),
                                answered: false,
                            },
                        )));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(error) => {
                        drop(pending);
                        let Some(kind) = layerfs_machine::route::accept::passing(&error) else {
                            return Err(error);
                        };
                        if limited.due(kind).is_some() {
                            log(&format!("workspace accept failed ({kind}): {error}"));
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
    }

    /// Triggers worker drain so Store lanes stop if the Workspace listener fails.
    pub fn drain(&self) {
        let mut activity = self.server.lock();
        self.server.drain(&mut activity);
    }

    /// Logs a message to the host worker's stderr log.
    pub fn log(&self, message: &str) {
        log(message);
    }
}

impl HostHandle {
    /// Binds all four host worker endpoints (`worker.sock`, `writes.sock`,
    /// `worker.ctl`, `ws.sock`) under the lifetime lock before releasing the
    /// startup lock, and marks this process as the host worker.
    pub fn bind(home: &Path) -> Result<(Self, HostWorkspace)> {
        crate::admin::host_worker::postgresql::limit_core_dumps();
        let started = record_startup_panics(home);
        let paths = HostPaths::new(home)
            .inspect_err(|error| record_worker_start_failure(home, &error.message))?;
        let guard = paths
            .try_hold()
            .inspect_err(|error| paths.record_start_failure(&error.message))?
            .ok_or_else(|| unavailable("another host worker owns the endpoint for this home"))?;
        crate::admin::open::host::mark_host_worker();
        let published = (|| {
            let hello = HostHello::own(&paths)?;
            let _home = layerfs_home::lock::home::take(home)?;
            layerfs_machine::record::machine::MachineRecord::admit_host(
                home,
                layerfs_home::names::HOST_MACHINE,
            )?;
            let listeners = [
                paths.bind(false, &guard)?,
                paths.bind_writes(&guard)?,
                paths.bind(true, &guard)?,
            ];
            let ws_listener = Arc::new(paths.bind_workspace(&guard)?);
            let ws_poll = ws_listener.clone();
            Ok::<_, SdkRefusal>((hello, listeners, ws_listener, ws_poll))
        })();
        let (hello, listeners, ws_listener, ws_poll) = match published {
            Ok(bound) => bound,
            Err(error) => {
                paths.record_start_failure(&error.message);
                let _ = paths.remove_endpoints(&guard);
                return Err(error);
            }
        };
        let setup = (|| -> io::Result<_> {
            for listener in &listeners {
                listener.set_nonblocking(true)?;
            }
            ws_listener.set_nonblocking(true)?;
            let (wake_read, wake) = UnixStream::pair()?;
            wake_read.set_nonblocking(true)?;
            wake.set_nonblocking(true)?;
            let (ws_stop, wake_ws) = UnixStream::pair()?;
            ws_stop.set_nonblocking(true)?;
            wake_ws.set_nonblocking(true)?;
            Ok((wake_read, wake, ws_stop, wake_ws))
        })();
        let (wake_read, wake, ws_stop, wake_ws) = match setup {
            Ok(pair) => pair,
            Err(error) => {
                let refusal = failed(error);
                paths.record_start_failure(&refusal.message);
                let _ = paths.remove_endpoints(&guard);
                return Err(refusal);
            }
        };
        paths.clear_start_failure();
        started.store(true, Ordering::Release);
        release_startup_lock();
        let ws_hello = HostHello {
            home_id: hello.home_id.clone(),
            generation: hello.generation.clone(),
            build: hello.build.clone(),
        };
        let server = Arc::new(HostServer {
            hello,
            home: paths.home.clone(),
            home_id: paths.home_id.clone(),
            identity: layerfs_home::record::process::identity(),
            activity: Mutex::new(Activity::new()),
            queued: Default::default(),
            writable: Condvar::new(),
            workspace_done: Condvar::new(),
            wake,
            wake_ws,
        });
        let ws_home = paths.home.clone();
        let handle = Self {
            paths,
            guard,
            listeners,
            ws_poll,
            wake_read: Some(wake_read),
            server: server.clone(),
        };
        let workspace = HostWorkspace {
            hello: ws_hello,
            home: ws_home,
            home_id: server.home_id.clone(),
            ws_listener,
            ws_stop,
            server,
        };
        Ok((handle, workspace))
    }

    /// Runs the Store worker lanes and idle exit loop until drain completes.
    pub fn serve_store(&mut self) -> io::Result<()> {
        let server = &*self.server;
        let wake_read = self
            .wake_read
            .take()
            .ok_or_else(|| io::Error::other("host worker Store loop already started"))?;
        let unpublish = || {
            if let Err(error) = self.paths.remove_endpoints(&self.guard) {
                log(&format!("idle socket removal failed: {}", error.message));
            }
        };
        let result = std::thread::scope(|scope| {
            let result = (|| {
                for lane in [CONTROL, ORDINARY, WRITES, POSTGRES] {
                    for _ in 0..lane.threads {
                        std::thread::Builder::new()
                            .name(lane.name.to_owned())
                            .spawn_scoped(scope, move || match lane.index == POSTGRES.index {
                                true => server.work_postgres(),
                                false => server.work(lane),
                            })?;
                    }
                }
                for _ in 0..super::write_queue::WRITE_THREADS {
                    std::thread::Builder::new()
                        .name("layerfs-host-write".to_owned())
                        .spawn_scoped(scope, move || server.work_writes())?;
                }
                let [ordinary, writes, control] = &self.listeners;
                server.listen(
                    [ordinary, writes, control],
                    &self.ws_poll,
                    wake_read,
                    &unpublish,
                )
            })();
            server.drain(&mut server.lock());
            result
        });
        result
    }

    /// Waits for active Workspace requests to finish, closes drained Stores,
    /// and removes all four endpoints under the lifetime lock.
    pub fn finish(self, served: io::Result<()>) -> Result<layerfs_machine::route::accept::Served> {
        {
            let mut activity = self.server.lock();
            self.server.drain(&mut activity);
            while activity.workspace > 0 {
                activity = self
                    .server
                    .workspace_done
                    .wait(activity)
                    .unwrap_or_else(|error| error.into_inner());
            }
        }
        drop(self.listeners);
        drop(self.ws_poll);
        self.server.close_drained_stores();
        let cleanup = self.paths.remove_endpoints(&self.guard);
        if let Err(error) = &cleanup {
            log(&format!("socket cleanup failed: {}", error.message));
        }
        served.map_err(failed)?;
        cleanup?;
        let requests = self.server.lock().answered;
        Ok(layerfs_machine::route::accept::Served { requests })
    }
}
