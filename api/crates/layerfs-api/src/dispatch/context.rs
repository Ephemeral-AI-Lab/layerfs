//! What one running call can reach: its home and its one event stream
//! (moved back from layerfs-home by layerfs-project#107; the entities take
//! the home and [`Events`] apart).
use super::answer::form::Asked;
use layerfs_home::reply::events::{Events, Stop};
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

/// What one running call can reach: its home and its event stream.
pub struct Context<'a> {
    /// The home every record lives in.
    pub home: PathBuf,
    /// The tag of the call's log line, if it has one (`log_tag`, else
    /// `LAYERFS_LOGS_TAG`): `workspace.exec` keeps it in its command's
    /// record.
    pub tag: Option<String>,
    asked: Asked,
    events: Events<'a>,
    stop: Stop,
}

impl<'a> Context<'a> {
    /// A call's context: its home, its log tag, what the caller asked of
    /// the answer (`detail`, `with`) and its one event stream.
    pub fn new(
        home: PathBuf,
        tag: Option<String>,
        asked: Asked,
        events: &'a mut dyn FnMut(SdkValue),
    ) -> Self {
        Self::with_stop(home, tag, asked, events, Stop::new())
    }

    /// A call's context with a per-call cooperative stop request beside `events`.
    pub fn with_stop(
        home: PathBuf,
        tag: Option<String>,
        asked: Asked,
        events: &'a mut dyn FnMut(SdkValue),
        stop: Stop,
    ) -> Self {
        Context {
            home,
            tag,
            asked,
            events: Events::with_stop(events, stop.clone()),
            stop,
        }
    }

    /// Returns this call's stop request handle.
    pub fn stop(&self) -> &Stop {
        &self.stop
    }

    /// Returns whether the caller requested this call to stop.
    pub fn stopped(&self) -> bool {
        self.stop.requested()
    }

    /// Whether the caller asked for section `name` (`--with`): a run
    /// function does that section's read only then.
    pub fn with(&self, name: &str) -> bool {
        self.asked.with(name)
    }

    /// Whether the caller asked for the long form (`--detail`): a call that
    /// makes both forms itself (the doctors) answers that one.
    pub fn detail(&self) -> bool {
        self.asked.detail
    }

    /// The home and the event stream at once, for an entity function that
    /// takes both.
    pub fn parts(&mut self) -> (&Path, &mut Events<'a>) {
        (&self.home, &mut self.events)
    }
}
