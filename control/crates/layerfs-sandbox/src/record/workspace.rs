//! A Workspace's record in its Sandbox's folder, `workspace/<id>.json`
//! (#536 C3; typed by layerfs-project#108): `{ v, id, name?, project,
//! store, branch, path, namespace, created, caller? }`, written once after its mount
//! succeeded and removed by its unmount. A Sandbox binds no project (records
//! layout 4): the Workspace names its project and the Store whose daemon
//! serves it, so every later call on it finds that daemon. As the Sandbox record does, it keeps unknown,
//! null and mistyped fields as read, in file order.
use layerfs_home::disk::{read_record, write_entity};
use layerfs_home::record::fields::{self, Fields};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The fields a Workspace record knows.
#[derive(Clone, Debug, PartialEq)]
enum Field {
    V(i64),
    Id(String),
    Name(String),
    Project(String),
    Store(String),
    Branch(String),
    Path(String),
    Namespace(i64),
    Created(i64),
    Caller(String),
}

impl fields::Field for Field {
    fn decode(name: &str, value: &SdkValue) -> Option<Self> {
        let text = || fields::text(value);
        let int = || fields::int(value);
        Some(match name {
            "v" => Self::V(int()?),
            "id" => Self::Id(text()?),
            "name" => Self::Name(text()?),
            "project" => Self::Project(text()?),
            "store" => Self::Store(text()?),
            "branch" => Self::Branch(text()?),
            "path" => Self::Path(text()?),
            "namespace" => Self::Namespace(int()?),
            "created" => Self::Created(int()?),
            "caller" => Self::Caller(text()?),
            _ => return None,
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Self::V(_) => "v",
            Self::Id(_) => "id",
            Self::Name(_) => "name",
            Self::Project(_) => "project",
            Self::Store(_) => "store",
            Self::Branch(_) => "branch",
            Self::Path(_) => "path",
            Self::Namespace(_) => "namespace",
            Self::Created(_) => "created",
            Self::Caller(_) => "caller",
        }
    }

    fn encode(&self) -> SdkValue {
        match self {
            Self::V(n) | Self::Namespace(n) | Self::Created(n) => SdkValue::Int(*n),
            Self::Id(text)
            | Self::Name(text)
            | Self::Project(text)
            | Self::Store(text)
            | Self::Branch(text)
            | Self::Path(text)
            | Self::Caller(text) => SdkValue::text(text),
        }
    }
}

/// One Workspace's record.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceRecord {
    fields: Fields<Field>,
}

impl WorkspaceRecord {
    /// The record at `path`, if there is one.
    pub fn read(path: &Path) -> Result<Option<Self>> {
        Ok(read_record(path)?.as_ref().map(Self::from_value))
    }

    pub(crate) fn from_value(value: &SdkValue) -> Self {
        Self {
            fields: Fields::decode(value),
        }
    }

    /// The record of a Workspace just mounted: its id (64 hex digits), its
    /// `name` if it has one, its project and Store (`of`: the project's
    /// name in its Store, and the Store's), Branch, kernel path, namespace
    /// and now.
    pub fn mounted(
        id: String,
        name: Option<&str>,
        (project, store): (&str, &str),
        (branch, path): (&str, &str),
        namespace: i64,
    ) -> Self {
        Self::mounted_by(
            id,
            name,
            (project, store),
            (branch, path),
            Some(namespace),
            None,
        )
    }

    /// [`mounted`] with the caller of the `workspace.mount` call, when it
    /// had one; no `namespace` yet before the mount's answer gives it.
    pub fn mounted_by(
        id: String,
        name: Option<&str>,
        (project, store): (&str, &str),
        (branch, path): (&str, &str),
        namespace: Option<i64>,
        caller: Option<&str>,
    ) -> Self {
        let mut known = vec![Field::Id(id)];
        known.extend(name.map(|name| Field::Name(name.to_owned())));
        known.extend([
            Field::Project(project.to_owned()),
            Field::Store(store.to_owned()),
            Field::Branch(branch.to_owned()),
            Field::Path(path.to_owned()),
        ]);
        known.extend(namespace.map(Field::Namespace));
        known.push(Field::Created(layerfs_home::disk::now_ms()));
        known.extend(caller.map(|caller| Field::Caller(caller.to_owned())));
        Self {
            fields: Fields::of(known),
        }
    }

    /// Writes the record at `path`, with its version.
    pub fn write(&self, path: &Path) -> Result<()> {
        write_entity(path, &self.fields.encode())
    }

    pub(crate) fn write_for(&self, path: &Path, instance: &[u8; 32]) -> Result<()> {
        write_entity(
            path,
            &layerfs_home::disk::with_field(
                self.fields.encode(),
                "instance",
                SdkValue::text(layerfs_protocol::sdk::hex(instance)),
            ),
        )
    }

    fn text(&self, pick: fn(&Field) -> Option<&String>) -> Option<&str> {
        self.fields.get(pick).map(String::as_str)
    }

    /// Its id, 64 hex digits.
    pub fn id(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Id(text) => Some(text),
            _ => None,
        })
    }

    /// The name its mount gave it, if any.
    pub fn name(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Name(text) => Some(text),
            _ => None,
        })
    }

    /// Its project's name in its Store.
    pub fn project(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Project(text) => Some(text),
            _ => None,
        })
    }

    /// The Store whose daemon serves it.
    pub fn store(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Store(text) => Some(text),
            _ => None,
        })
    }

    /// Its project as a call names it, `<store>/<project>`.
    pub fn qualified(&self) -> Option<String> {
        Some(format!("{}/{}", self.store()?, self.project()?))
    }

    /// Its Branch.
    pub fn branch(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Branch(text) => Some(text),
            _ => None,
        })
    }

    /// Its kernel path.
    pub fn path(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Path(text) => Some(text),
            _ => None,
        })
    }

    /// When it was mounted, in milliseconds since 1970.
    pub fn created(&self) -> Option<i64> {
        self.fields.get(|f| match f {
            Field::Created(ms) => Some(*ms),
            _ => None,
        })
    }

    /// The caller of the mount that made it, if it had one. A record an
    /// earlier build wrote has none.
    pub fn caller(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Caller(text) => Some(text),
            _ => None,
        })
    }

    /// Its daemon namespace.
    pub fn namespace(&self) -> Option<i64> {
        self.fields.get(|f| match f {
            Field::Namespace(n) => Some(*n),
            _ => None,
        })
    }
}

/// The Workspaces a folder scope lets a call name (D4): those of its
/// project and, when it has a Branch namespace, on a Branch of it. Both
/// sides that keep Workspace records, the home and a machine's worker,
/// check a record with [`WorkspaceScope::holds`]. As text, which a
/// `sandbox.host` frame carries, it is `<store>/<project>`, with
/// `/<namespace>` after it when there is one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceScope {
    /// The project, `<store>/<project>`.
    pub project: String,
    /// The Branch namespace: Branches named `<namespace>.<name>`.
    pub namespace: Option<String>,
}

impl WorkspaceScope {
    /// The scope `text` names; refused `InvalidInput` when it names none.
    pub fn parse(text: &str) -> Result<Self> {
        let (project, namespace) = match text.match_indices('/').nth(1) {
            Some((at, _)) => (&text[..at], Some(&text[at + 1..])),
            None => (text, None),
        };
        layerfs_home::names::project(project).map_err(|why| refused("InvalidInput", why))?;
        Ok(Self {
            project: project.to_owned(),
            namespace: namespace.map(str::to_owned),
        })
    }

    /// Whether `record` is a Workspace of the scope. With a namespace, a
    /// record that names no Branch is not.
    pub fn holds(&self, record: &WorkspaceRecord) -> bool {
        let in_namespace = |namespace: &str| {
            (record.branch())
                .and_then(|branch| branch.strip_prefix(namespace))
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|name| !name.is_empty())
        };
        record.qualified().as_deref() == Some(self.project.as_str())
            && self.namespace.as_deref().is_none_or(in_namespace)
    }
}

impl std::fmt::Display for WorkspaceScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.project)?;
        match &self.namespace {
            Some(namespace) => write!(f, "/{namespace}"),
            None => Ok(()),
        }
    }
}
