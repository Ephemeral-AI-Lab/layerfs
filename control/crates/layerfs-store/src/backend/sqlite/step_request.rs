//! One step on a sqlite Store's file (layerfs-project#109): the typed
//! request [`steps::run`](super::steps::run) takes, and the `store.file`
//! frame it travels in to a worker, `{ op, args: { store, store_record?,
//! ... } }`, encoded by the caller and decoded once in the worker.
use layerfs_home::reply::outcome::refused;
use layerfs_home::reply::values::take_field;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::borrow::Cow;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// A step and its arguments.
#[derive(Clone, Debug, PartialEq)]
pub enum StoreStep {
    /// Whether the file is there, its size and the free bytes.
    Stat,
    /// An empty Store made at the file's place, by the identity its record
    /// (sent with the step) holds: `store create --machine`.
    Create,
    /// The history heads of the Store's file as it is, for a live read's
    /// `behind`: it reads the file and opens no Store.
    Heads,
    /// The compaction operation recorded beside the Store, for a live read.
    ///
    /// It reads only `<store>.compact-op`; never the Store database, an
    /// artifact or a directory listing.
    CompactOp,
    /// The idle Store's bytes, sha256 and heads.
    Snapshot,
    /// A consistent snapshot of the live Store, staged beside it.
    Stage,
    /// Drops the staged snapshot.
    Unstage,
    /// A piece of the file (or, `staged`, of its staged snapshot).
    Read {
        /// Where the piece starts.
        offset: u64,
        /// Its length, at most [`CHUNK`](super::steps::CHUNK).
        len: u64,
        /// From the staged snapshot.
        staged: bool,
    },
    /// A piece of the transfer's staging file.
    Write {
        /// Where the piece goes; 0 starts the file again.
        offset: u64,
        /// The piece.
        bytes: Vec<u8>,
    },
    /// The staged copy is the snapshot: its `bytes`, `sha256` and
    /// `heads` (each null when the snapshot lacked it).
    Verify {
        /// The snapshot's length.
        bytes: Option<i64>,
        /// Its sha256, as hex.
        sha256: Option<String>,
        /// Its heads, as hex.
        heads: Option<String>,
    },
    /// Renames the verified copy into place.
    Install,
    /// Deletes a copy the record does not name.
    Retire,
    /// Deletes the Store's whole directory on the machine.
    Remove,
    /// Check the binding before issuing a one-operation removal fingerprint.
    PrepareRemove,
    /// Writes the project entries a worker keeps beside the Store, rebuilt
    /// from the Store file it holds, by the record sent with the step:
    /// after a move installs the file there, and in the repair a move to
    /// the machine the Store is already on runs.
    Entries,
}

/// A step on Store `store`, with the Store record a stage opens it by.
#[derive(Clone, Debug)]
pub struct StepFrame {
    /// The Store.
    pub store: String,
    /// Its record, sent with every step of a backup, with a create and
    /// with the entries step.
    pub store_record: Option<SdkValue>,
    /// The step.
    pub step: StoreStep,
}

impl StoreStep {
    /// Its name in the frame.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Stat => "stat",
            Self::Create => "create",
            Self::Heads => "heads",
            Self::CompactOp => "compact-op",
            Self::Snapshot => "snapshot",
            Self::Stage => "stage",
            Self::Unstage => "unstage",
            Self::Read { .. } => "read",
            Self::Write { .. } => "write",
            Self::Verify { .. } => "verify",
            Self::Install => "install-copy",
            Self::Retire => "retire",
            Self::Remove => "remove-copy",
            Self::PrepareRemove => "prepare-remove",
            Self::Entries => "entries",
        }
    }
}

/// A non-negative whole `name` of the frame's args.
fn int(args: &SdkValue, name: &str) -> Result<u64> {
    match args.get(name) {
        Some(SdkValue::Int(n)) if *n >= 0 => Ok(*n as u64),
        _ => Err(refused(
            "InvalidInput",
            format!("`{name}` must be a whole number"),
        )),
    }
}

impl StepFrame {
    /// Step `step` on Store `store`, without its record.
    pub fn on(store: &str, step: StoreStep) -> Self {
        Self {
            store: store.to_owned(),
            store_record: None,
            step,
        }
    }

    /// Bind this step to the original move or explicit removal.
    pub fn placement(mut self, id: &str) -> Self {
        self.store_record = Some(layerfs_home::disk::with_field(
            self.store_record.unwrap_or_default(),
            "placement",
            SdkValue::text(id),
        ));
        self
    }

    pub(super) fn owner(&self) -> Result<&str> {
        self.store_record
            .as_ref()
            .and_then(|r| r.get_text("placement"))
            .filter(|id| !id.is_empty())
            .ok_or_else(|| refused("Conflict", "missing Store copy identity"))
    }

    /// The `store.file` frame.
    pub fn encode(&self) -> SdkValue {
        self.clone().into_encoded()
    }

    /// Encode a consumed step, moving the write chunk into the frame.
    pub fn into_encoded(self) -> SdkValue {
        let placed = self
            .store_record
            .as_ref()
            .is_some_and(|record| record.get("placement").is_some());
        let op = match self.step {
            StoreStep::Snapshot if placed => "snapshot-copy",
            StoreStep::Read { staged: false, .. } if placed => "read-copy",
            StoreStep::Write { .. } if placed => "write-copy",
            StoreStep::Verify { .. } if placed => "verify-copy",
            StoreStep::Entries if placed => "entries-copy",
            _ => self.step.name(),
        };
        let int = |n: u64| SdkValue::Int(n as i64);
        let mut fields = vec![("store", SdkValue::text(self.store))];
        if let Some(record) = self.store_record {
            fields.push(("store_record", record));
        }
        match self.step {
            StoreStep::Read {
                offset,
                len,
                staged,
            } => {
                fields.extend([("offset", int(offset)), ("len", int(len))]);
                if staged {
                    fields.push(("staged", SdkValue::Bool(true)));
                }
            }
            StoreStep::Write { offset, bytes } => {
                fields.extend([("offset", int(offset)), ("bytes", SdkValue::Bytes(bytes))]);
            }
            StoreStep::Verify {
                bytes,
                sha256,
                heads,
            } => {
                fields.extend([
                    ("bytes", bytes.map(SdkValue::Int).unwrap_or_default()),
                    ("sha256", SdkValue::opt_text(sha256)),
                    ("heads", SdkValue::opt_text(heads)),
                ]);
            }
            _ => {}
        }
        SdkValue::map([
            ("op", SdkValue::text(op)),
            ("args", layerfs_home::reply::values::map_of(fields)),
        ])
    }

    /// A `store.file` frame, refused in the order the worker always
    /// refused it: no step name, no Store, a bad Store name, an unknown
    /// step, then each step's arguments.
    pub fn decode(frame: &SdkValue) -> Result<Self> {
        let args = frame.get("args").unwrap_or(&SdkValue::Null);
        Self::from_args(frame.get_text("op"), Cow::Borrowed(args))
    }

    /// Decode the worker's received frame without copying its write chunk.
    pub fn decode_owned(mut frame: SdkValue) -> Result<Self> {
        let args = take_field(&mut frame, "args").unwrap_or_default();
        Self::from_args(frame.get_text("op"), Cow::Owned(args))
    }

    fn from_args(op: Option<&str>, mut args: Cow<'_, SdkValue>) -> Result<Self> {
        let op = op.ok_or_else(|| refused("InvalidInput", "Store step name"))?;
        let store = args
            .get_text("store")
            .ok_or_else(|| refused("InvalidInput", "a Store step names its Store"))?;
        layerfs_home::names::StoreName::parse(store)?;
        let store = store.to_owned();
        let step = match op {
            "stat" => StoreStep::Stat,
            "create" => StoreStep::Create,
            "heads" => StoreStep::Heads,
            "compact-op" => StoreStep::CompactOp,
            "snapshot" | "snapshot-copy" => StoreStep::Snapshot,
            "stage" => StoreStep::Stage,
            "unstage" => StoreStep::Unstage,
            "read" | "read-copy" => StoreStep::Read {
                offset: int(&args, "offset")?,
                len: int(&args, "len")?,
                staged: matches!(args.get("staged"), Some(SdkValue::Bool(true))),
            },
            "write" | "write-copy" => {
                let offset = int(&args, "offset")?;
                let bytes = match &mut args {
                    Cow::Borrowed(args) => args
                        .get("bytes")
                        .filter(|value| matches!(value, SdkValue::Bytes(_)))
                        .cloned(),
                    Cow::Owned(args) => take_field(args, "bytes"),
                };
                let Some(SdkValue::Bytes(bytes)) = bytes else {
                    return Err(refused("InvalidInput", "`bytes` must be bytes"));
                };
                StoreStep::Write { offset, bytes }
            }
            "verify" | "verify-copy" => StoreStep::Verify {
                bytes: args.get_int("bytes"),
                sha256: args.get_text("sha256").map(str::to_owned),
                heads: args.get_text("heads").map(str::to_owned),
            },
            // Different verbs prevent older workers ignoring a guard. Retire is local.
            "install-copy" => StoreStep::Install,
            "prepare-remove" => StoreStep::PrepareRemove,
            "remove-copy" => StoreStep::Remove,
            "entries" | "entries-copy" => StoreStep::Entries,
            _ => return Err(refused("InvalidInput", format!("no Store step {op}"))),
        };
        let frame = Self {
            store,
            store_record: args.get("store_record").cloned(),
            step,
        };
        if op.ends_with("-copy") {
            frame.owner()?;
            if matches!(frame.step, StoreStep::Read { staged: true, .. }) {
                return Err(refused("Conflict", "a Store copy cannot read a backup"));
            }
        }
        Ok(frame)
    }
}
