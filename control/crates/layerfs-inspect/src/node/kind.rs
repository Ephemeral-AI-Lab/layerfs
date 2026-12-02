//! The ten node kinds `tree` and `doctor` walk (layerfs-project#227 §1.1)
//! and their ids, `<kind>:<name>`.
//!
//! A node is keyed by its own kind word (`{ "machine": "docker", .. }`)
//! and carries `id` as the stable key for front ends. Names cannot contain
//! `:`, `/` or `@` (`layerfs_home::names`), so an id parses at its first
//! `:` and a compound name at its kind's separator: a daemon
//! `<sandbox>/<store>`, a Workspace `<sandbox>:<workspace>`, a Store
//! reached from a machine `<store>@<machine>`, a project `<store>/<project>`.
use layerfs_protocol::sdk::SdkValue;
use std::fmt;

/// A kind of node, in the order lists and the tree show them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// The home itself: the root, with no name.
    Home,
    /// A machine.
    Machine,
    /// A machine's worker, named by its machine.
    Worker,
    /// A Sandbox.
    Sandbox,
    /// A Sandbox's daemon of one Store, named `<sandbox>/<store>`.
    Daemon,
    /// A Workspace, named `<sandbox>:<workspace>`.
    Workspace,
    /// A Store.
    Store,
    /// A PostgreSQL Store as reached from one machine, `<store>@<machine>`.
    StoreReach,
    /// A project, named `<store>/<project>`.
    Project,
    /// A bucket.
    Bucket,
}

impl Kind {
    /// Every kind, in the order of §1.1.
    pub const ALL: [Kind; 10] = [
        Kind::Home,
        Kind::Machine,
        Kind::Worker,
        Kind::Sandbox,
        Kind::Daemon,
        Kind::Workspace,
        Kind::Store,
        Kind::StoreReach,
        Kind::Project,
        Kind::Bucket,
    ];

    /// The kind's own word: the key that names a node of this kind and the
    /// prefix of its id.
    pub fn word(self) -> &'static str {
        match self {
            Kind::Home => "home",
            Kind::Machine => "machine",
            Kind::Worker => "worker",
            Kind::Sandbox => "sandbox",
            Kind::Daemon => "daemon",
            Kind::Workspace => "workspace",
            Kind::Store => "store",
            Kind::StoreReach => "store_reach",
            Kind::Project => "project",
            Kind::Bucket => "bucket",
        }
    }

    /// The kind whose word is `word`.
    pub fn named(word: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.word() == word)
    }

    /// The key of a parent's list of nodes of this kind, which is also the
    /// progress phase while they are walked (`<kind>_count` beside a list
    /// cut at 20).
    pub fn list(self) -> &'static str {
        match self {
            Kind::Home => "homes",
            Kind::Machine => "machines",
            Kind::Worker => "workers",
            Kind::Sandbox => "sandboxes",
            Kind::Daemon => "daemons",
            Kind::Workspace => "workspaces",
            Kind::Store => "stores",
            Kind::StoreReach => "store_reaches",
            Kind::Project => "projects",
            Kind::Bucket => "buckets",
        }
    }

    /// The kinds listed directly under a node of this kind (§1.1), in the
    /// order its lists appear. A worker is listed only under a worker
    /// machine (not `host` or `native`), a `store_reach` only for a
    /// PostgreSQL Store attached to a machine other than the caller's own.
    pub fn children(self) -> &'static [Kind] {
        match self {
            Kind::Home => &[Kind::Machine, Kind::Store, Kind::Bucket],
            Kind::Machine => &[Kind::Worker, Kind::Sandbox, Kind::StoreReach],
            Kind::Sandbox => &[Kind::Daemon],
            Kind::Daemon => &[Kind::Workspace],
            Kind::Store => &[Kind::Project],
            Kind::Worker | Kind::Workspace | Kind::StoreReach | Kind::Project | Kind::Bucket => &[],
        }
    }

    /// The separator inside this kind's compound name, when it has one.
    pub fn separator(self) -> Option<char> {
        match self {
            Kind::Daemon | Kind::Project => Some('/'),
            Kind::Workspace => Some(':'),
            Kind::StoreReach => Some('@'),
            _ => None,
        }
    }
}

/// A node's id: its kind and its name (empty for the home).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id {
    /// Its kind.
    pub kind: Kind,
    /// Its name: `<m>`, `<s>/<store>`, `<s>:<w>`, `<store>@<m>`,
    /// `<store>/<p>`, or empty for the home.
    pub name: String,
}

impl Id {
    /// The node of `kind` named `name`.
    pub fn new(kind: Kind, name: impl Into<String>) -> Self {
        Id {
            kind,
            name: name.into(),
        }
    }

    /// The home's id.
    pub fn home() -> Self {
        Id::new(Kind::Home, "")
    }

    /// Parses `home` or `<kind>:<name>`; None for an unknown kind, an empty
    /// name, or a compound name without exactly its two parts.
    pub fn parse(text: &str) -> Option<Self> {
        if text == "home" {
            return Some(Id::home());
        }
        let (word, name) = text.split_once(':')?;
        let kind = Kind::named(word).filter(|kind| *kind != Kind::Home)?;
        let id = Id::new(kind, name);
        id.valid().then_some(id)
    }

    /// Whether the name fits its kind: non-empty parts, and the kind's
    /// separator exactly once (or not at all for a simple name).
    pub fn valid(&self) -> bool {
        let bad = |part: &str| part.is_empty() || part.contains([':', '/', '@']);
        match (self.kind, self.kind.separator()) {
            (Kind::Home, _) => self.name.is_empty(),
            (_, None) => !bad(&self.name),
            (_, Some(sep)) => match self.name.split_once(sep) {
                Some((left, right)) => !bad(left) && !bad(right),
                None => false,
            },
        }
    }

    /// The two parts of a compound name (`(<sandbox>, <store>)` for a
    /// daemon); None for a simple name.
    pub fn parts(&self) -> Option<(&str, &str)> {
        self.name.split_once(self.kind.separator()?)
    }

    /// `(<kind word>, <name>)`: the key that names the node in an answer.
    pub fn key(&self) -> (String, SdkValue) {
        (self.kind.word().to_owned(), SdkValue::text(&self.name))
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::Home => f.write_str("home"),
            kind => write!(f, "{}:{}", kind.word(), self.name),
        }
    }
}
