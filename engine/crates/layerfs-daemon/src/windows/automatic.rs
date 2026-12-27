//! An opt-in timer shares the authenticated host's single control loop.
//! Waiting for socket readiness or the next tick does not run a checkpoint.
use super::{
    checkpoint::Source,
    local::{hex, random},
    Result,
};
use crate::Owner;
use layerfs_store_service::store::BoundWorkspace;
use layerfs_winfsp::Drive;
use mio::{Events, Interest, Poll, Token};
use std::{
    io,
    net::{TcpListener, TcpStream},
    num::NonZeroU32,
    time::{Duration, Instant},
};

pub(super) enum Listener {
    Plain(TcpListener),
    Timed(Box<Schedule>),
}

pub(super) struct Schedule {
    listener: mio::net::TcpListener,
    poll: Poll,
    events: Events,
    interval: Duration,
    due: Option<Instant>,
    slot: String,
    saved: Option<Receipt>,
    failure: Option<String>,
}

struct Receipt {
    revision: i64,
    base: [u8; 32],
    token: String,
    identity: (u64, u64),
}

impl Listener {
    pub(super) fn new(listener: TcpListener, seconds: Option<NonZeroU32>) -> Result<Self> {
        let Some(seconds) = seconds else {
            return Ok(Self::Plain(listener));
        };
        let interval = Duration::from_secs(u64::from(seconds.get()));
        listener.set_nonblocking(true)?;
        let mut listener = mio::net::TcpListener::from_std(listener);
        let poll = Poll::new()?;
        poll.registry()
            .register(&mut listener, Token(0), Interest::READABLE)?;
        Ok(Self::Timed(Box::new(Schedule {
            listener,
            poll,
            events: Events::with_capacity(1),
            interval,
            due: Some(Instant::now() + interval),
            slot: format!("auto-{}", hex(&random::<16>()?)),
            saved: None,
            failure: None,
        })))
    }

    /// Default mounts use the original blocking accept. An enabled mount
    /// checks its clock even when a continuous stream of clients is ready.
    pub(super) fn accept(
        &mut self,
        drive: &Drive,
        source: &Source<'_>,
        owner: &Owner,
        workspace: &BoundWorkspace,
    ) -> Result<TcpStream> {
        match self {
            Self::Plain(listener) => Ok(listener.accept()?.0),
            Self::Timed(timer) => timer.accept(drive, source, owner, workspace),
        }
    }

    pub(super) fn status(&self) -> String {
        let Self::Timed(timer) = self else {
            return String::new();
        };
        let mut summary = format!(
            " auto_slot={} auto_seconds={}",
            timer.slot,
            timer.interval.as_secs()
        );
        if let Some(last) = &timer.saved {
            summary.push_str(&format!(
                " auto_checkpoint={} auto_revision={}",
                last.token, last.revision
            ));
        }
        match &timer.failure {
            Some(message) => summary.push_str(&format!(" auto_state=failed auto_error={message}")),
            None => summary.push_str(" auto_state=enabled"),
        }
        summary
    }
}

impl Schedule {
    fn accept(
        &mut self,
        drive: &Drive,
        source: &Source<'_>,
        owner: &Owner,
        workspace: &BoundWorkspace,
    ) -> Result<TcpStream> {
        loop {
            if self.due.is_some_and(|due| Instant::now() >= due) {
                match self.tick(drive, source, owner, workspace) {
                    Ok(()) => self.due = Some(Instant::now() + self.interval),
                    Err(error) => {
                        // A failed export is terminal for this timer. Keep
                        // serving manual requests and expose the exact error.
                        self.due = None;
                        self.failure = Some(error.to_string().replace(['\r', '\n'], " "));
                    }
                }
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let stream = TcpStream::from(stream);
                    stream.set_nonblocking(false)?;
                    return Ok(stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // Windows reserves an all-ones millisecond timeout for
                    // an infinite wait. Slice very long finite waits only.
                    let wait = self.due.map(|due| {
                        due.saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(u32::MAX as u64 - 1))
                    });
                    self.poll.poll(&mut self.events, wait)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn tick(
        &mut self,
        drive: &Drive,
        source: &Source<'_>,
        owner: &Owner,
        workspace: &BoundWorkspace,
    ) -> Result<()> {
        let state = owner.client().state(workspace.route())?;
        if state.dirty_inodes == 0 && state.dirty_directory_entries == 0
            || self
                .saved
                .as_ref()
                .is_some_and(|last| last.revision == state.revision && last.base == state.base_root)
        {
            return Ok(());
        }
        // A busy observation never starts an export. Sample again under
        // the native guard, as an application could just have closed a file.
        drive.if_idle(|| -> Result<()> {
            let state = owner.client().state(workspace.route())?;
            if state.captured.is_some() || state.consolidating.is_some() || state.base_readers != 0
            {
                return Ok(());
            }
            let prior = self.saved.as_ref().map(|r| r.identity);
            let (token, identity) = source.rotate(owner, workspace, &self.slot, prior)?;
            self.saved = Some(Receipt {
                revision: state.revision,
                base: state.base_root,
                token,
                identity,
            });
            Ok(())
        })
    }
}
