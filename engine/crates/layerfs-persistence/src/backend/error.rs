//! The typed backend failure shared by both engines, its refusal texts and
//! the outcome classification of every error that crosses the seam.
/// The typed failure of one backend call, shared by both engines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackendError {
    /// A lock or session was held; the call had no effect.
    Busy,
    /// The Store was closed while the call waited for, or before, its turn.
    Closed,
    /// The server answered a new connection with an error (no such
    /// database, failed authentication): no session, so nothing ran.
    Rejected,
    /// A signal interrupted the cross-process writer wait (Linux or macOS).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Cancelled,
    /// The Store or its session is read-only; the call had no effect.
    ReadOnly,
    /// §10: the Store path no longer names the file this handle opened.
    Stale,
    /// The Store definitely ran out of a resource; the call had no effect.
    Capacity,
    /// The reply or stored layout violated a checked invariant.
    Integrity,
    /// A SQLite Store of schema version 1 (before #91): refused at open by
    /// name, never misread; nothing converts it (#804).
    SchemaVersion1,
    /// A SQLite Store of schema version 2 (before #776's Commit attempt):
    /// refused at open by name; [`OLD_STORE_UPGRADER`] converts it (#804).
    SchemaVersion2,
    /// A SQLite Store of schema version 3 (before #1104's Commit author):
    /// refused at open by name; [`OLD_STORE_UPGRADER`] converts it (#804).
    SchemaVersion3,
    /// A SQLite Store of schema version 4 (before each Commit's author was
    /// named its caller): refused at open by name;
    /// [`OLD_STORE_UPGRADER`] converts it (#804).
    SchemaVersion4,
    /// A PostgreSQL Store of schema version 2, written before 2.0's ancestor
    /// lists and pack directories (#758): refused at open, never converted.
    PostgresSchema2,
    /// A PostgreSQL Store of schema version 3, written before each Commit
    /// recorded its attempt (#776 R1): refused at open;
    /// [`OLD_STORE_UPGRADER`] converts it (#804).
    PostgresSchema3,
    /// A PostgreSQL Store of schema version 4, written before each Commit
    /// could record its author (#1104): refused at open;
    /// [`OLD_STORE_UPGRADER`] converts it (#804).
    PostgresSchema4,
    /// A PostgreSQL Store of schema version 5, written before each Commit's
    /// author was named its caller: refused at open;
    /// [`OLD_STORE_UPGRADER`] converts it (#804).
    PostgresSchema5,
    /// A PostgreSQL Store of schema version 6, written before `object_location`
    /// enforced `UNIQUE (object_id)`: refused at open; only `store upgrade`
    /// converts it (#389).
    PostgresSchema6,
    /// A PostgreSQL Store of schema version 7, whose `object_location` still
    /// kept the 8-byte-prefix index beside its unique id key: refused at
    /// open; only `store upgrade` converts it (#1417).
    PostgresSchema7,
    /// A Hybrid PostgreSQL Store of schema version 9 (catalog + external packs):
    /// refused by name when opened through an inline schema-8 handle (#525).
    PostgresSchema9Hybrid,
    /// An inline PostgreSQL Store of schema version 8: refused by name when
    /// opened through a Hybrid schema-9 handle (#525).
    PostgresSchema8Inline,
    /// Stored SQLite layout is not implemented; this is not a corruption verdict.
    UnsupportedSchemaVersion(i64),
    /// A transaction- or statement-pooling PostgreSQL proxy cannot hold
    /// session-scoped state or advisory locks (#776 C1, #813).
    TransactionPooled,
    /// A writable session's URL names more than one server or enables
    /// `load_balance_hosts` (#812): refused before any dial.
    MultiHost,
    /// A publication's delta record would end a stored chain past its role's
    /// depth cap, so nobody could read it: refused whole, nothing stored (#1439).
    DeepChain,
    /// A delta record's base is not stored where the Save read it, so what the
    /// Save measured says nothing about the chain: refused whole (#1439).
    BaseElsewhere,
    /// A publication's delta record names a base that is not stored, so nobody
    /// could read it: refused whole, nothing stored.
    LostBase,
    /// The outcome is not proven: the failure may have committed.
    Unknown,
}
/// The refusal a transaction-pooled PostgreSQL connection gets (#776 C1, #813).
pub(crate) const TRANSACTION_POOLED: &str = "transaction-pooled PostgreSQL connection";
/// The refusal a writable session's multi-server URL gets (#812).
pub(crate) const MULTI_HOST: &str =
    "a writable PostgreSQL Store URL must name one server: it lists more than one host, \
hostaddr or port, or sets load_balance_hosts (#812); reconnect with \
`layerfs store connect <store> <url>` giving one address, and put failover behind one VIP \
or session-mode proxy";
/// The refusal of a publication that holds a record nobody could read (#1439).
pub(crate) const DEEP_CHAIN: &str = "delta chain past its depth cap; nothing was stored";
/// The refusal of a record whose base lies elsewhere than it was read (#1439).
pub(crate) const BASE_ELSEWHERE: &str =
    "delta base stored elsewhere than the Save read it; nothing was stored";
/// The refusal of a publication on a base that was removed from outside.
pub(crate) const LOST_BASE: &str = "delta base is no longer stored; nothing was stored";
/// The refusal a schema version 1 SQLite Store gets at open.
pub(crate) const SCHEMA_VERSION_1: &str =
    "schema version 1 Store (one row per inode value and binding hint, before #91): \
not supported by this release, which has no upgrade for it";
/// [`OLD_STORE_UPGRADER`] as a literal, for the refusals: the one place
/// that names the release. It prints the version of LayerFS 2.0.1, which
/// answers `Busy` for some of these Stores, so the commit tells it apart.
macro_rules! old_store_upgrader {
    () => {
        "the LayerFS pre-release nightly-20261228-0319 on GitHub (commit c4dda4357882)"
    };
}
/// An earlier release that converts a Store written before LayerFS 2.0.0,
/// and where to get it.
pub const OLD_STORE_UPGRADER: &str = old_store_upgrader!();
/// [`GC_INTENT_COMMIT`] as a literal, for the refusal of schema version 2.
macro_rules! gc_intent_commit {
    () => {
        "dcd0fa2c30"
    };
}
/// A commit whose build adds the table `gc_intent` to an early Store of
/// schema version 2, which [`OLD_STORE_UPGRADER`] refuses without it.
pub const GC_INTENT_COMMIT: &str = gc_intent_commit!();
/// The refusal of a format only builds before LayerFS 2.0.0 wrote: what it
/// is, and [`OLD_STORE_UPGRADER`]. It names no call that removes the Store.
macro_rules! before_2_0 {
    (sqlite, $what:literal) => {
        concat!(
            before_2_0!(way, $what),
            "; if you have only a backup of it, restore that with the same release \
under a new name and back it up again"
        )
    };
    (postgresql, $what:literal) => {
        concat!(
            before_2_0!(way, $what),
            "; if it is not in the home, connect it with that release first"
        )
    };
    (way, $what:literal) => {
        concat!(
            $what,
            ": written before LayerFS 2.0.0 and not opened by this release; keep it, \
unmount its Workspaces and run `layerfs store upgrade <store>` on it once with ",
            old_store_upgrader!()
        )
    };
}
/// The refusal a schema version 2 SQLite Store gets at open (#776 R1).
pub(crate) const SCHEMA_VERSION_2: &str = concat!(
    before_2_0!(
        sqlite,
        "SQLite Store schema version 2 (before each Commit recorded its attempt, #776)"
    ),
    "; if that release answers `no such table: gc_intent`, first restore or open it with a \
build of commit ",
    gc_intent_commit!(),
    " in an empty home of its own, back it up there, and restore that backup with the \
pre-release"
);
/// The refusal a schema version 3 SQLite Store gets at open (#1104).
pub(crate) const SCHEMA_VERSION_3: &str = before_2_0!(
    sqlite,
    "SQLite Store schema version 3 (before each Commit could record its author, #1104)"
);
/// The refusal a PostgreSQL Store of schema version 2 gets at open (#758 D5).
pub(crate) const POSTGRES_SCHEMA_2: &str =
    "PostgreSQL Store schema version 2 (before 2.0's ancestor lists and pack directories, #758): \
not supported by this release and not migrated; create a new Store";
/// The refusal a PostgreSQL Store of schema version 3 gets at open (#776 R1).
pub(crate) const POSTGRES_SCHEMA_3: &str = before_2_0!(
    postgresql,
    "PostgreSQL Store schema version 3 (before each Commit recorded its attempt, #776)"
);
/// The refusal a PostgreSQL Store of schema version 4 gets at open (#1104).
pub(crate) const POSTGRES_SCHEMA_4: &str = before_2_0!(
    postgresql,
    "PostgreSQL Store schema version 4 (before each Commit could record its author, #1104)"
);
/// The refusal a schema version 4 SQLite Store gets at open.
pub(crate) const SCHEMA_VERSION_4: &str = before_2_0!(
    sqlite,
    "SQLite Store schema version 4 (before each Commit's author was named its caller)"
);
/// The refusal a schema version 5 PostgreSQL Store gets at open.
pub(crate) const POSTGRES_SCHEMA_5: &str = before_2_0!(
    postgresql,
    "PostgreSQL Store schema version 5 (before each Commit's author was named its caller)"
);
/// The refusal a schema version 6 PostgreSQL Store gets at open.
pub(crate) const POSTGRES_SCHEMA_6: &str =
    "PostgreSQL Store schema version 6 (before object_location enforced UNIQUE on object_id): \
not opened by this release; upgrade it in place with `layerfs store upgrade <store>`";
/// The refusal a schema version 7 PostgreSQL Store gets at open.
pub(crate) const POSTGRES_SCHEMA_7: &str =
    "PostgreSQL Store schema version 7 (before the redundant object_location prefix index was dropped): \
not opened by this release; upgrade it in place with `layerfs store upgrade <store>`";
/// The refusal an inline schema-8 open returns for a Hybrid schema-9 Store (#525).
pub(crate) const POSTGRES_SCHEMA_9_HYBRID: &str =
    "PostgreSQL Store schema version 9 is a Hybrid external-pack Store (#525); \
open it with Hybrid external pack configuration instead of inline schema 8";
/// The refusal a Hybrid schema-9 open returns for an inline schema-8 Store (#525).
pub(crate) const POSTGRES_SCHEMA_8_INLINE: &str =
    "PostgreSQL Store schema version 8 is an inline Store; \
open it inline (no in-place conversion to Hybrid schema 9)";
/// The refusals of a Store of an older schema version that this release
/// does not open: [`upgradable_store`] tells which `store upgrade` converts.
const OUTDATED: [&str; 9] = [
    SCHEMA_VERSION_2,
    SCHEMA_VERSION_3,
    SCHEMA_VERSION_4,
    POSTGRES_SCHEMA_2,
    POSTGRES_SCHEMA_3,
    POSTGRES_SCHEMA_4,
    POSTGRES_SCHEMA_5,
    POSTGRES_SCHEMA_6,
    POSTGRES_SCHEMA_7,
];
/// The open refusal of an older-format Store that `text` carries, if any:
/// one of the exact statuses such a Store is refused with at open
/// ([`OUTDATED`]), as it is or inside the text of an error that wraps it.
pub fn outdated_store(text: &str) -> Option<&'static str> {
    OUTDATED.into_iter().find(|status| text.contains(status))
}
/// Whether older-format refusal `text` names a Store `store upgrade` brings
/// to the latest format (PostgreSQL 6 and 7), as against one this release
/// has no step for: a PostgreSQL Store that no release converts is
/// disconnected, any other kept (#804, #1706).
pub fn upgradable_store(text: &str) -> bool {
    [POSTGRES_SCHEMA_6, POSTGRES_SCHEMA_7]
        .into_iter()
        .any(|status| text.contains(status))
}
/// Whether refusal `text` names a Store only builds before LayerFS 2.0.0
/// wrote (SQLite 2 to 4, PostgreSQL 3 to 5): [`OLD_STORE_UPGRADER`] upgrades it,
/// so its refusal names that release and it gets no fix.
pub fn store_before_2_0(text: &str) -> bool {
    [
        SCHEMA_VERSION_2,
        SCHEMA_VERSION_3,
        SCHEMA_VERSION_4,
        POSTGRES_SCHEMA_3,
        POSTGRES_SCHEMA_4,
        POSTGRES_SCHEMA_5,
    ]
    .into_iter()
    .any(|status| text.contains(status))
}
impl From<BackendError> for layerfs_storage::port::PersistenceError {
    fn from(e: BackendError) -> Self {
        match e {
            BackendError::Unknown => Self::Uncertain,
            BackendError::Busy => Self::Busy,
            BackendError::Integrity => Self::Malformed,
            BackendError::SchemaVersion1 => Self::Refused {
                status: SCHEMA_VERSION_1.to_owned(),
            },
            BackendError::SchemaVersion2 => Self::Refused {
                status: SCHEMA_VERSION_2.to_owned(),
            },
            BackendError::SchemaVersion3 => Self::Refused {
                status: SCHEMA_VERSION_3.to_owned(),
            },
            BackendError::SchemaVersion4 => Self::Refused {
                status: SCHEMA_VERSION_4.to_owned(),
            },
            BackendError::PostgresSchema2 => Self::Refused {
                status: POSTGRES_SCHEMA_2.to_owned(),
            },
            BackendError::PostgresSchema3 => Self::Refused {
                status: POSTGRES_SCHEMA_3.to_owned(),
            },
            BackendError::PostgresSchema4 => Self::Refused {
                status: POSTGRES_SCHEMA_4.to_owned(),
            },
            BackendError::PostgresSchema5 => Self::Refused {
                status: POSTGRES_SCHEMA_5.to_owned(),
            },
            BackendError::PostgresSchema6 => Self::Refused {
                status: POSTGRES_SCHEMA_6.to_owned(),
            },
            BackendError::PostgresSchema7 => Self::Refused {
                status: POSTGRES_SCHEMA_7.to_owned(),
            },
            BackendError::PostgresSchema9Hybrid => Self::Refused {
                status: POSTGRES_SCHEMA_9_HYBRID.to_owned(),
            },
            BackendError::PostgresSchema8Inline => Self::Refused {
                status: POSTGRES_SCHEMA_8_INLINE.to_owned(),
            },
            BackendError::UnsupportedSchemaVersion(version) => Self::Refused {
                status: format!("unsupported SQLite Store schema version {version}; supported versions are 96/97/98 and 102/103/104; no migration performed"),
            },
            BackendError::TransactionPooled => Self::Refused {
                status: format!("unsupported: {TRANSACTION_POOLED}"),
            },
            BackendError::MultiHost => Self::Refused {
                status: MULTI_HOST.to_owned(),
            },
            BackendError::DeepChain => Self::Refused {
                status: DEEP_CHAIN.to_owned(),
            },
            BackendError::BaseElsewhere => Self::Refused {
                status: BASE_ELSEWHERE.to_owned(),
            },
            BackendError::LostBase => Self::Refused {
                status: LOST_BASE.to_owned(),
            },
            // §10: the definite out-of-space refusal, named explicitly so a
            // new variant cannot silently inherit a capacity verdict.
            BackendError::Capacity => Self::Refused {
                status: "Capacity".to_owned(),
            },
            _ => Self::Refused {
                status: format!("{e:?}"),
            },
        }
    }
}
impl From<BackendError> for layerfs_history::HistoryError {
    fn from(e: BackendError) -> Self {
        match e {
            BackendError::Busy => Self::Busy,
            // The writer was never obtained; nothing was attempted.
            BackendError::Closed | BackendError::Rejected | BackendError::Cancelled => {
                Self::OwnershipUnavailable
            }
            BackendError::ReadOnly => Self::ContinuityUnavailable,
            // §10: the file was replaced or moved under this handle.
            BackendError::Stale => Self::StaleStore,
            BackendError::Capacity => Self::Capacity("persistence"),
            BackendError::Integrity => Self::Integrity("persistence"),
            BackendError::DeepChain => Self::Integrity(DEEP_CHAIN),
            BackendError::BaseElsewhere => Self::Integrity(BASE_ELSEWHERE),
            BackendError::LostBase => Self::Integrity(LOST_BASE),
            BackendError::SchemaVersion1 => Self::Integrity(SCHEMA_VERSION_1),
            BackendError::SchemaVersion2 => Self::Integrity(SCHEMA_VERSION_2),
            BackendError::SchemaVersion3 => Self::Integrity(SCHEMA_VERSION_3),
            BackendError::SchemaVersion4 => Self::Integrity(SCHEMA_VERSION_4),
            BackendError::PostgresSchema2 => Self::Integrity(POSTGRES_SCHEMA_2),
            BackendError::PostgresSchema3 => Self::Integrity(POSTGRES_SCHEMA_3),
            BackendError::PostgresSchema4 => Self::Integrity(POSTGRES_SCHEMA_4),
            BackendError::PostgresSchema5 => Self::Integrity(POSTGRES_SCHEMA_5),
            BackendError::PostgresSchema6 => Self::Integrity(POSTGRES_SCHEMA_6),
            BackendError::PostgresSchema7 => Self::Integrity(POSTGRES_SCHEMA_7),
            BackendError::PostgresSchema9Hybrid => Self::Unsupported(POSTGRES_SCHEMA_9_HYBRID),
            BackendError::PostgresSchema8Inline => Self::Unsupported(POSTGRES_SCHEMA_8_INLINE),
            BackendError::UnsupportedSchemaVersion(_) => {
                Self::Unsupported("SQLite Store schema version")
            }
            BackendError::TransactionPooled => Self::Unsupported(TRANSACTION_POOLED),
            BackendError::MultiHost => Self::Unsupported(MULTI_HOST),
            BackendError::Unknown => Self::UnknownOutcome,
        }
    }
}

/// Recognizes uncertain outcomes without inspecting error text or guessing rollback.
pub(crate) trait OutcomeError {
    fn uncertain(&self) -> bool;
}
impl OutcomeError for BackendError {
    fn uncertain(&self) -> bool {
        *self == Self::Unknown
    }
}
impl OutcomeError for layerfs_storage::port::PersistenceError {
    fn uncertain(&self) -> bool {
        matches!(self, Self::Uncertain)
    }
}
impl OutcomeError for layerfs_history::HistoryError {
    fn uncertain(&self) -> bool {
        self.unknown()
    }
}
