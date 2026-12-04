//! Bounded windows between the snapshot owner and the content checkers.
use super::{
    reader::{
        fetch_packs, LocationRows, Locations, ObjectReads, PackRequest, PackResults, Packs, Reader,
        PACK_BYTES,
    },
    view::View,
    Options,
};
use crate::backend::error::BackendError;
use layerfs_content::ObjectId;
use layerfs_storage::{
    location::{InodeValueRow, ObjectLocation, SignatureRow},
    port::PersistenceError,
    StoragePolicy,
};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct Window {
    pub ids: Vec<ObjectId>,
    // Store windows already know which physical packs they must audit.
    pub packs: Vec<PackRequest>,
    pub(super) locations: Option<Locations>,
}

pub(crate) struct Prepared {
    locations: Locations,
    pub packs: Packs,
    pub audit_packs: bool,
}

impl Prepared {
    fn fetch(
        read: &dyn ObjectReads,
        window: Window,
        options: Options<'_>,
    ) -> Result<Self, BackendError> {
        let locations = window.locations.unwrap_or_else(|| {
            let mut locations = Locations::default();
            locations.fetch(read, &window.ids, options);
            locations
        });
        options.check()?;
        let audit_packs = !window.packs.is_empty();
        let requests = if !audit_packs {
            let mut bytes = 0;
            locations
                .packs(&window.ids)
                .into_iter()
                .enumerate()
                .take_while(|&(index, (_, length))| {
                    bytes += length;
                    index == 0 || bytes <= PACK_BYTES
                })
                .map(|(_, request)| request)
                .collect()
        } else {
            window.packs
        };
        let packs = fetch_packs(read, &requests, options);
        options.check()?;
        Ok(Self {
            locations,
            packs,
            audit_packs,
        })
    }

    pub(super) fn pack_id(&self, id: &ObjectId) -> Option<i64> {
        self.locations.pack_id(id)
    }

    pub fn install(self, reader: &Reader<'_>) {
        reader.stage(self.locations, self.packs);
    }
}

enum Input {
    Acquired(Prepared),
    Pending(Window),
}

pub(crate) type Job = Box<dyn FnOnce(&Reader<'_>, &dyn ObjectReads, Options<'_>) + Send>;

type Read = Box<dyn FnOnce(&dyn ObjectReads, Options<'_>) + Send>;

enum Event {
    Read(Read),
    Checked,
}

pub(crate) struct Pipeline<'a> {
    options: Options<'a>,
    jobs: Vec<SyncSender<Job>>,
    index: usize,
    local: Option<(&'a dyn ObjectReads, Receiver<Event>)>,
}

pub(crate) type Ticket<T> = Receiver<Result<T, BackendError>>;

impl<'a> Pipeline<'a> {
    pub fn local<T>(
        view: &dyn View,
        policy: StoragePolicy,
        ceiling: i64,
        options: Options<'_>,
        run: impl FnOnce(&mut Pipeline<'_>) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        std::thread::scope(|scope| {
            let (jobs, queue) = mpsc::sync_channel(1);
            let (events, receive) = mpsc::channel();
            let worker = std::thread::Builder::new()
                .name("verify-check".into())
                .spawn_scoped(scope, move || {
                    let read = LocalReads { events, options };
                    worker(&read, policy, ceiling, options, queue, || {
                        let _ = read.events.send(Event::Checked);
                    })
                })
                .map_err(|_| BackendError::Capacity)?;
            let mut pipeline = Pipeline {
                options,
                jobs: vec![jobs],
                index: 0,
                local: Some((view.content(), receive)),
            };
            let result = run(&mut pipeline);
            // Drop both channels before joining, including any outstanding
            // reply senders queued by a checker after the last result read.
            drop(pipeline);
            let worker = worker.join().map_err(|_| BackendError::Unknown)?;
            result.and_then(|value| worker.map(|()| value))
        })
    }

    pub fn remote(options: Options<'a>, jobs: Vec<SyncSender<Job>>) -> Self {
        Self {
            options,
            jobs,
            index: 0,
            local: None,
        }
    }

    pub(super) fn feeds_local_checker(&self) -> bool {
        self.local.is_some()
    }

    pub fn width(&self) -> usize {
        // One being checked and one acquired by the SQLite owner, or one
        // window per PostgreSQL reader. Every result is retired in order.
        if self.local.is_some() {
            2
        } else {
            self.jobs.len()
        }
    }

    pub fn submit<T: Send + 'static>(
        &mut self,
        window: Window,
        check: impl FnOnce(&Reader<'_>, Prepared, Options<'_>) -> Result<T, BackendError>
            + Send
            + 'static,
    ) -> Result<Ticket<T>, BackendError> {
        self.options.check()?;
        let (answer, ticket) = mpsc::sync_channel(1);
        let input = match &self.local {
            Some((read, _)) => Input::Acquired(Prepared::fetch(*read, window, self.options)?),
            None => Input::Pending(window),
        };
        let job: Job = Box::new(move |reader, read, options| {
            let result = options
                .check()
                .and_then(|()| match input {
                    Input::Acquired(prepared) => Ok(prepared),
                    Input::Pending(window) => Prepared::fetch(read, window, options),
                })
                .and_then(|input| check(reader, input, options));
            let _ = answer.send(result);
        });
        let lane = &self.jobs[self.index];
        lane.send(job).map_err(|_| BackendError::Closed)?;
        self.index = (self.index + 1) % self.jobs.len();
        Ok(ticket)
    }

    pub fn receive<T>(&self, ticket: Ticket<T>) -> Result<T, BackendError> {
        let Some((read, events)) = &self.local else {
            loop {
                self.options.check()?;
                match ticket.recv_timeout(POLL) {
                    Ok(result) => return result,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(BackendError::Closed),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        };
        loop {
            self.options.check()?;
            match ticket.try_recv() {
                Ok(result) => return result,
                Err(TryRecvError::Disconnected) => return Err(BackendError::Closed),
                Err(TryRecvError::Empty) => {}
            }
            match events.recv_timeout(POLL) {
                Ok(Event::Read(request)) => request(*read, self.options),
                Ok(Event::Checked) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(BackendError::Closed),
            }
        }
    }
}

const POLL: Duration = Duration::from_millis(10);

pub(crate) fn worker(
    read: &dyn ObjectReads,
    policy: StoragePolicy,
    ceiling: i64,
    options: Options<'_>,
    jobs: Receiver<Job>,
    checked: impl Fn(),
) -> Result<(), BackendError> {
    let reader =
        Reader::with_policy(read, policy, ceiling, options).map_err(|_| BackendError::Integrity)?;
    for job in jobs {
        options.check()?;
        job(&reader, read, options);
        checked();
    }
    Ok(())
}

struct LocalReads<'a> {
    events: mpsc::Sender<Event>,
    options: Options<'a>,
}

impl LocalReads<'_> {
    fn ask<T: Send + 'static>(
        &self,
        read: impl FnOnce(&dyn ObjectReads, Options<'_>) -> Result<T, PersistenceError> + Send + 'static,
    ) -> Result<T, PersistenceError> {
        self.options.check()?;
        let (reply, answer) = mpsc::sync_channel(1);
        self.events
            .send(Event::Read(Box::new(move |view, options| {
                let _ = reply.send(read(view, options));
            })))
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        answer
            .recv()
            .map_err(|_| PersistenceError::BackendUnavailable)?
    }
}

impl ObjectReads for LocalReads<'_> {
    fn locate_rows(&self, ids: &[ObjectId]) -> LocationRows {
        let ids = ids.to_vec();
        self.ask(move |read, _| read.locate_rows(&ids))
    }

    fn location(&self, id: &ObjectId) -> Result<Option<ObjectLocation>, PersistenceError> {
        let id = *id;
        self.ask(move |read, _| read.location(&id))
    }
    fn packs(&self, requests: &[PackRequest], _: Options<'_>) -> PackResults {
        let count = requests.len();
        let requests = requests.to_vec();
        self.ask(move |read, options| Ok(read.packs(&requests, options)))
            .unwrap_or_else(|e| vec![Err(e); count])
    }
    fn inode_values(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError> {
        let ids = ids.to_vec();
        self.ask(move |read, _| read.inode_values(&ids))
    }
    fn signatures(&self) -> Result<Vec<SignatureRow>, PersistenceError> {
        self.ask(|read, _| read.signatures())
    }
}
