//! One daemon a Sandbox's home record names (`daemons`, records layout 4):
//! the Store it serves, the Workspaces it holds at most (K, read when it
//! starts), whether its start is known to have finished (`starting` is
//! written under the home lock before the mount that starts it is sent, so
//! a Store in-use check sees it from then on) and, where the home reaches
//! that daemon directly (#535 G4), the forward of its port, and, for a
//! PostgreSQL Store whose address or login changed since it was connected,
//! which one its last mount dialled (`dials`, a token, never a login). One
//! entry per Store: a Sandbox runs at most one daemon of each Store. As the Sandbox
//! record does, it keeps unknown, null and mistyped fields as read.
use super::daemon::Forward;
use layerfs_home::record::fields::{self, Fields};
use layerfs_protocol::sdk::SdkValue;

/// The fields a daemon entry knows.
#[derive(Clone, Debug, PartialEq)]
enum Field {
    Store(String),
    Workspaces(i64),
    State(String),
    Forward(Forward),
    Dials(String),
}

/// A daemon whose start was sent and whose outcome is not yet recorded.
pub const STARTING: &str = "starting";
/// A daemon whose start the mount that started it answered.
pub const STARTED: &str = "started";

impl fields::Field for Field {
    fn decode(name: &str, value: &SdkValue) -> Option<Self> {
        Some(match name {
            "store" => Self::Store(fields::text(value)?),
            "workspaces" => Self::Workspaces(fields::int(value)?),
            "state" => Self::State(fields::text(value)?),
            "forward" => Self::Forward(Forward::decode(value)?),
            "dials" => Self::Dials(fields::text(value)?),
            _ => return None,
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Store(_) => "store",
            Self::Workspaces(_) => "workspaces",
            Self::State(_) => "state",
            Self::Forward(_) => "forward",
            Self::Dials(_) => "dials",
        }
    }

    fn encode(&self) -> SdkValue {
        match self {
            Self::Workspaces(n) => SdkValue::Int(*n),
            Self::Forward(forward) => forward.encode(),
            Self::Store(text) | Self::State(text) | Self::Dials(text) => SdkValue::text(text),
        }
    }
}

/// One daemon of a Sandbox, as its home record keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct DaemonEntry {
    fields: Fields<Field>,
}

impl DaemonEntry {
    /// The entry of the daemon of Store `store` a mount is about to start,
    /// holding at most `workspaces` Workspaces: `starting`.
    pub fn starting(store: &str, workspaces: u32) -> Self {
        Self {
            fields: Fields::of([
                Field::Store(store.to_owned()),
                Field::Workspaces(i64::from(workspaces)),
                Field::State(STARTING.to_owned()),
            ]),
        }
    }

    /// The entry `value` holds, when it is a map naming a Store.
    pub fn decode(value: &SdkValue) -> Option<Self> {
        let entry = matches!(value, SdkValue::Map(_)).then(|| Self {
            fields: Fields::decode(value),
        })?;
        entry.store().is_some().then_some(entry)
    }

    /// The entry as written.
    pub fn to_record(&self) -> SdkValue {
        self.fields.encode()
    }

    /// The Store its daemon serves.
    pub fn store(&self) -> Option<&str> {
        self.fields
            .get(|f| match f {
                Field::Store(text) => Some(text),
                _ => None,
            })
            .map(String::as_str)
    }

    /// The Workspaces its daemon holds at most, as recorded.
    pub fn workspaces(&self) -> Option<u32> {
        self.fields
            .get(|f| match f {
                Field::Workspaces(n) => Some(*n),
                _ => None,
            })
            .and_then(|n| u32::try_from(n).ok())
    }

    /// Whether its start's outcome is not recorded yet.
    pub fn is_starting(&self) -> bool {
        self.fields.get(|f| match f {
            Field::State(text) => Some(text.as_str()),
            _ => None,
        }) != Some(STARTED)
    }

    /// The entry of a daemon whose start finished.
    pub fn started(mut self) -> Self {
        self.fields.set(Field::State(STARTED.to_owned()));
        self
    }

    /// The Store's `dial_revision` when a mount last found or started its
    /// daemon with that address and login; `None` for one never changed.
    pub fn dials(&self) -> Option<&str> {
        self.fields.get(|f| match f {
            Field::Dials(text) => Some(text.as_str()),
            _ => None,
        })
    }

    /// The entry of a daemon that dials the Store as of `revision`.
    pub fn dialling(mut self, revision: Option<&str>) -> Self {
        if let Some(revision) = revision {
            self.fields.set(Field::Dials(revision.to_owned()));
        }
        self
    }

    /// The forward of its daemon's port to this host (#535 G4), if any.
    pub fn forward(&self) -> Option<&Forward> {
        self.fields.get(|f| match f {
            Field::Forward(forward) => Some(forward),
            _ => None,
        })
    }

    /// The entry with the forward of its daemon's port.
    pub fn with_forward(mut self, forward: Forward) -> Self {
        self.fields.set(Field::Forward(forward));
        self
    }
}
