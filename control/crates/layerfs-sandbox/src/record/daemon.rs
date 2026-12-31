//! What reopens a started Sandbox's environment and each of its daemons
//! (layerfs-project #108, typed; records layout 4). On the side that runs
//! it (`native`'s home, a machine's worker) the Sandbox record's
//! `environment` names the environment: its directory, identity, image,
//! labels and, for a namespaces one, its init stages
//! (`discovery::save_environment`); each daemon's own record,
//! `daemon/<store>/record.json` in the Sandbox folder, names that Store's
//! daemon process, its directory, port and the Workspaces it holds at most
//! (`discovery::save_daemon`). A record of the retired docker backend has
//! no `runtime` (D-8). As the Sandbox record does, it keeps unknown, null
//! and mistyped fields as read, in file order.
use layerfs_home::record::fields::{self, Fields};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The daemon mount protocol version this build starts daemons with:
/// 1 = legacy two-step Mount + Attach; 2 = single combined Request::Mount (tag 33).
pub const MOUNT_PROTOCOL: i64 = 2;

/// The fields a daemon record knows.
#[derive(Clone, Debug, PartialEq)]
enum Field {
    Platform(String),
    Name(String),
    Container(String),
    Runtime(String),
    Uid(i64),
    Gid(i64),
    Directory(String),
    Pid(i64),
    Start(String),
    Boot(String),
    Port(i64),
    Image(String),
    Labels(Vec<(String, String)>),
    Network(String),
    Store(String),
    Workspaces(i64),
    Inner(String),
    MountProtocol(i64),
}

/// Labels stored as `[{ key, value }]`, each exactly those two texts.
fn labels(value: &SdkValue) -> Option<Vec<(String, String)>> {
    let SdkValue::List(items) = value else {
        return None;
    };
    (items.iter())
        .map(|item| match item {
            SdkValue::Map(fields) => match fields.as_slice() {
                [(k, SdkValue::Text(key)), (v, SdkValue::Text(value))]
                    if k == "key" && v == "value" =>
                {
                    Some((key.clone(), value.clone()))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

impl fields::Field for Field {
    fn decode(name: &str, value: &SdkValue) -> Option<Self> {
        let text = || fields::text(value);
        let int = || fields::int(value);
        Some(match name {
            "platform" => Self::Platform(text()?),
            "name" => Self::Name(text()?),
            "container" => Self::Container(text()?),
            "runtime" => Self::Runtime(text()?),
            "uid" => Self::Uid(int()?),
            "gid" => Self::Gid(int()?),
            "directory" => Self::Directory(text()?),
            "pid" => Self::Pid(int()?),
            "start" => Self::Start(text()?),
            "boot" => Self::Boot(text()?),
            "port" => Self::Port(int()?),
            "image" => Self::Image(text()?),
            "labels" => Self::Labels(labels(value)?),
            "network" => Self::Network(text()?),
            "store" => Self::Store(text()?),
            "workspaces" => Self::Workspaces(int()?),
            "inner" => Self::Inner(text()?),
            "mount_protocol" => Self::MountProtocol(int()?),
            _ => return None,
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Platform(_) => "platform",
            Self::Name(_) => "name",
            Self::Container(_) => "container",
            Self::Runtime(_) => "runtime",
            Self::Uid(_) => "uid",
            Self::Gid(_) => "gid",
            Self::Directory(_) => "directory",
            Self::Pid(_) => "pid",
            Self::Start(_) => "start",
            Self::Boot(_) => "boot",
            Self::Port(_) => "port",
            Self::Image(_) => "image",
            Self::Labels(_) => "labels",
            Self::Network(_) => "network",
            Self::Store(_) => "store",
            Self::Workspaces(_) => "workspaces",
            Self::Inner(_) => "inner",
            Self::MountProtocol(_) => "mount_protocol",
        }
    }

    fn encode(&self) -> SdkValue {
        match self {
            Self::Uid(n)
            | Self::Gid(n)
            | Self::Pid(n)
            | Self::Port(n)
            | Self::Workspaces(n)
            | Self::MountProtocol(n) => SdkValue::Int(*n),
            Self::Labels(labels) => SdkValue::List(
                (labels.iter())
                    .map(|(key, value)| {
                        SdkValue::map([
                            ("key", SdkValue::text(key)),
                            ("value", SdkValue::text(value)),
                        ])
                    })
                    .collect(),
            ),
            Self::Platform(text)
            | Self::Name(text)
            | Self::Container(text)
            | Self::Runtime(text)
            | Self::Directory(text)
            | Self::Start(text)
            | Self::Boot(text)
            | Self::Image(text)
            | Self::Network(text)
            | Self::Store(text)
            | Self::Inner(text) => SdkValue::text(text),
        }
    }
}

/// A local environment or daemon as its Sandbox's side records it.
pub struct Local {
    /// The platform the call named (#529).
    pub platform: String,
    /// Its directory's name, `<prefix><id>`.
    pub name: String,
    /// Its runtime id.
    pub container: String,
    /// `native` or `namespaces`.
    pub runtime: &'static str,
    /// Its commands' identity.
    pub uid: u32,
    /// Its commands' group.
    pub gid: u32,
    /// Its directory.
    pub directory: String,
    /// Its process id, start time and boot (32 hex digits): a daemon's,
    /// or a namespaces environment's outer init stage; none for a process
    /// (macOS) environment, which is folders only.
    pub process: Option<(u32, u64, String)>,
    /// A daemon's listener port; none for an environment.
    pub port: Option<u16>,
    /// The image it runs (`local` for native).
    pub image: String,
    /// Its labels.
    pub labels: Vec<(String, String)>,
    /// A namespaces Sandbox's own network, `<host end> <guest address>/31`.
    pub network: Option<String>,
}

/// One Sandbox's daemon record.
#[derive(Clone, Debug, PartialEq)]
pub struct DaemonRecord {
    fields: Fields<Field>,
}

impl DaemonRecord {
    /// The daemon record `value` holds, when it is a map (the codec's read).
    pub fn decode(value: &SdkValue) -> Option<Self> {
        matches!(value, SdkValue::Map(_)).then(|| Self::from_record(value))
    }

    /// Daemon record `value` (a map; anything else has no fields).
    pub fn from_record(value: &SdkValue) -> Self {
        Self {
            fields: Fields::decode(value),
        }
    }

    /// The record as written (the codec's write).
    pub fn to_record(&self) -> SdkValue {
        self.fields.encode()
    }

    /// A local environment or daemon.
    pub fn local(local: Local) -> Self {
        let mut known = vec![
            Field::Platform(local.platform),
            Field::Name(local.name),
            Field::Container(local.container),
            Field::Runtime(local.runtime.to_owned()),
            Field::Uid(i64::from(local.uid)),
            Field::Gid(i64::from(local.gid)),
            Field::Directory(local.directory),
        ];
        if let Some((pid, start, boot)) = local.process {
            known.extend([
                Field::Pid(i64::from(pid)),
                Field::Start(start.to_string()),
                Field::Boot(boot),
            ]);
        }
        known.extend(local.port.map(|port| Field::Port(i64::from(port))));
        known.extend([Field::Image(local.image), Field::Labels(local.labels)]);
        known.extend(local.network.map(Field::Network));
        Self {
            fields: Fields::of(known),
        }
    }

    /// The record naming the Store its daemon serves and the Workspaces it
    /// holds at most (`workspaces`).
    pub fn of_store(mut self, store: &str, workspaces: u32) -> Self {
        self.fields.set(Field::Store(store.to_owned()));
        self.fields.set(Field::Workspaces(i64::from(workspaces)));
        self.fields.set(Field::MountProtocol(MOUNT_PROTOCOL));
        self
    }

    /// Records the mount protocol version the daemon was started with.
    pub fn with_mount_protocol(mut self, protocol: i64) -> Self {
        self.fields.set(Field::MountProtocol(protocol));
        self
    }

    /// The mount protocol version the daemon was started with (`None` for older
    /// records written before combined Mount).
    pub fn mount_protocol(&self) -> Option<i64> {
        self.int(|f| match f {
            Field::MountProtocol(n) => Some(*n),
            _ => None,
        })
    }

    /// The record naming a namespaces environment's inner init stage,
    /// PID 1 of its namespaces, which every daemon start enters (`<pid>:<start
    /// time>`).
    pub fn with_inner(mut self, pid: u32, start: u64) -> Self {
        self.fields.set(Field::Inner(format!("{pid}:{start}")));
        self
    }

    fn text(&self, pick: fn(&Field) -> Option<&String>) -> Option<&str> {
        self.fields.get(pick).map(String::as_str)
    }

    fn int(&self, pick: fn(&Field) -> Option<i64>) -> Option<i64> {
        self.fields.get(pick)
    }

    /// The platform it names (#529).
    pub fn platform(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Platform(text) => Some(text),
            _ => None,
        })
    }

    /// Its directory's (or the docker backend's container's) name.
    pub fn name(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Name(text) => Some(text),
            _ => None,
        })
    }

    /// Its runtime id.
    pub fn container(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Container(text) => Some(text),
            _ => None,
        })
    }

    /// Its runtime: `native`, `namespaces`, or none for the retired docker
    /// backend's.
    pub fn runtime(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Runtime(text) => Some(text),
            _ => None,
        })
    }

    /// Its commands' uid.
    pub fn uid(&self) -> Option<i64> {
        self.int(|f| match f {
            Field::Uid(n) => Some(*n),
            _ => None,
        })
    }

    /// Its commands' gid.
    pub fn gid(&self) -> Option<i64> {
        self.int(|f| match f {
            Field::Gid(n) => Some(*n),
            _ => None,
        })
    }

    /// Its directory.
    pub fn directory(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Directory(text) => Some(text),
            _ => None,
        })
    }

    /// Its process id.
    pub fn pid(&self) -> Option<i64> {
        self.int(|f| match f {
            Field::Pid(n) => Some(*n),
            _ => None,
        })
    }

    /// Its process's start time, as recorded.
    pub fn start(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Start(text) => Some(text),
            _ => None,
        })
    }

    /// Its process's boot, 32 hex digits, as recorded.
    pub fn boot(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Boot(text) => Some(text),
            _ => None,
        })
    }

    /// Its listener port.
    pub fn port(&self) -> Option<i64> {
        self.int(|f| match f {
            Field::Port(n) => Some(*n),
            _ => None,
        })
    }

    /// The image it runs.
    pub fn image(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Image(text) => Some(text),
            _ => None,
        })
    }

    /// The Store a daemon serves.
    pub fn store(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Store(text) => Some(text),
            _ => None,
        })
    }

    /// The Workspaces a daemon holds at most, as recorded.
    pub fn workspaces(&self) -> Option<u32> {
        self.int(|f| match f {
            Field::Workspaces(n) => Some(*n),
            _ => None,
        })
        .and_then(|n| u32::try_from(n).ok())
    }

    /// A namespaces environment's inner init stage: its process id and
    /// start time.
    pub fn inner(&self) -> Option<(u32, u64)> {
        let text = self.text(|f| match f {
            Field::Inner(text) => Some(text),
            _ => None,
        })?;
        let (pid, start) = text.split_once(':')?;
        Some((pid.parse().ok()?, start.parse().ok()?))
    }

    /// A namespaces Sandbox's own network, `<host end> <guest
    /// address>/31`, when recorded.
    pub fn network(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Network(text) => Some(text),
            _ => None,
        })
    }

    /// Its labels, `[{ key, value }]`; none when it records none, and a
    /// list of any other shape is refused.
    pub fn labels(&self) -> Result<Vec<(String, String)>> {
        let known = self.fields.get(|f| match f {
            Field::Labels(labels) => Some(labels),
            _ => None,
        });
        match (known, self.fields.kept("labels")) {
            (Some(labels), _) => Ok(labels.clone()),
            (None, Some(_)) => Err(refused("InvalidInput", "local Sandbox record labels")),
            (None, None) => Ok(Vec::new()),
        }
    }

    /// Whether it names the retired docker backend: `runtime` `docker`, or
    /// none at all, which only a docker record lacked.
    pub fn retired(&self) -> bool {
        matches!(self.runtime(), None | Some("docker"))
    }
}
