//! How a dead `backup.restore` settles (stopfix J1): the restore's part of
//! the one settle core, deciding from this machine's own files whether the
//! install happened (`After`) or not (`Before`).
use crate::admin::record::intent;
use crate::admin::record::settle;
use crate::admin::record::store::StoreRecord;
use crate::admin::route::executor::{self, Executor};
use crate::admin::stage::stage;
use crate::backup::copy as remote;
use crate::backup::copy::link::StoreLink;
use crate::data::project::record::project::ProjectRecord;
use crate::data::project::record::restored::{self, records, Found, Restored};
use layerfs_home::disk::{self, paths};
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::Decision;
use layerfs_home::reply::outcome::failed;
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

fn file_identity_if_exists(path: &Path) -> Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some((meta.dev(), meta.ino()))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error)),
    }
}

fn parse_u64(value: Option<&SdkValue>) -> Option<u64> {
    match value? {
        SdkValue::Text(text) => text.parse().ok(),
        SdkValue::Int(n) => u64::try_from(*n).ok(),
        _ => None,
    }
}

fn staged_identity(args: &SdkValue) -> Option<(u64, u64)> {
    let staged = args.get("staged")?;
    Some((parse_u64(staged.get("dev"))?, parse_u64(staged.get("ino"))?))
}

enum InstallState {
    After,
    BeforeKnown,
    BeforeUnknown,
}

fn settled_state(
    destination: &Path,
    record: &StoreRecord,
    bucket: &str,
    op: &Op,
) -> Result<InstallState> {
    let resolved_not_installed = op.phase() == "install" || !op.uncertain();
    let Some(current) = file_identity_if_exists(destination)? else {
        return Ok(if resolved_not_installed {
            InstallState::BeforeKnown
        } else {
            InstallState::BeforeUnknown
        });
    };
    if let Some(staged) = staged_identity(op.args()) {
        return Ok(if current == staged {
            InstallState::After
        } else if resolved_not_installed {
            InstallState::BeforeKnown
        } else {
            InstallState::BeforeUnknown
        });
    }
    if !op.uncertain() {
        return Ok(InstallState::BeforeKnown);
    }
    let linked = record.link(bucket).and_then(|link| link.heads());
    let now = remote::heads(destination).map_err(failed)?;
    Ok(if linked.as_deref() != Some(hex(&now).as_str()) {
        InstallState::After
    } else if op.uncertain() {
        InstallState::BeforeUnknown
    } else {
        InstallState::BeforeKnown
    })
}

fn settled_link(record: &StoreRecord, bucket: &str, file: &str, op: &Op) -> Option<StoreLink> {
    let bytes = op
        .args()
        .get_int("bytes")
        .and_then(|n| u64::try_from(n).ok());
    let sha256 = match op.args().get("sha256") {
        Some(SdkValue::Bytes(bytes)) => <[u8; 32]>::try_from(bytes.as_slice()).ok(),
        Some(SdkValue::Text(text)) => crate::backup::bucket::pieces::parse_hex32(text),
        _ => None,
    };
    let heads = match op.args().get("heads") {
        Some(SdkValue::Bytes(bytes)) => <[u8; 32]>::try_from(bytes.as_slice()).ok(),
        Some(SdkValue::Text(text)) => crate::backup::bucket::pieces::parse_hex32(text),
        _ => None,
    };
    if let (Some(bytes), Some(sha256)) = (bytes, sha256) {
        return Some(StoreLink::new(
            file,
            "restore",
            bytes,
            &sha256,
            heads.as_ref(),
        ));
    }
    let existing = record.link(bucket)?.to_record().clone();
    let fields = match existing {
        SdkValue::Map(entries) => SdkValue::Map(
            entries
                .into_iter()
                .filter(|(k, _)| k != crate::admin::status::get::ATTEMPT)
                .collect(),
        ),
        other => other,
    };
    Some(StoreLink::from_record(fields))
}

/// What a dead restore decided `After` writes into the home's project
/// entries: the restored Store's projects, read outside every lock. The
/// entries themselves are read only under the home lock the settle holds
/// ([`Rebuild::write`]), so nothing read from them before it is written
/// back (#373 B5).
pub(crate) struct Rebuild {
    store: String,
    restored: Restored,
    found: Vec<Found>,
}

impl Rebuild {
    /// Under the home lock, once [`Rebuild::refuse_live`] found no live
    /// operation in the way: writes the record of each restored project
    /// whose entry is not complete and removes the entries of projects the
    /// restored Store does not hold, as the restore itself does.
    pub(crate) fn write(&self, home: &Path) -> Result<()> {
        records(home, &self.store, &self.restored, &self.found)?
            .write(home)
            .map(drop)
    }

    /// Under the home lock, before [`Rebuild::write`]: when the write would
    /// rewrite or remove an entry a live operation holds, refuses `Busy`
    /// naming that operation, so `ended`, the restore's `op`, stays for a
    /// call after it ends (S3); a lease or mount then goes on
    /// (`settle::settle_dead`, #373 review F7).
    pub(crate) fn refuse_live(&self, home: &Path, ended: &Op) -> Result<()> {
        let entries = paths::store_dir(home, &self.store).join("project");
        for name in paths::names(&entries).map_err(failed)? {
            // an entry that does not read is rewritten or removed as before
            let Ok(Some(entry)) = ProjectRecord::read(home, &self.store, &name) else {
                continue;
            };
            let Some(held) = entry.op().filter(Op::owner_alive) else {
                continue;
            };
            // a restored project's complete entry is left as it is
            if self.found.iter().any(|found| found.name == name) && restored::complete(&entry) {
                continue;
            }
            let why = format!(
                "the ended {} ({}) of Store {} would rewrite or remove its entry; it settles once \
                 that operation ends",
                ended.name(),
                ended.id(),
                self.store
            );
            let project = format!("{}/{name}", self.store);
            return Err(layerfs_home::record::settle::busy(
                "project", &project, &held, &why,
            ));
        }
        Ok(())
    }
}

/// Decides a dead owner's `backup.restore` intent by comparing `store.sqlite`'s
/// `(dev, ino)` against `op.args.staged` (#225 step 2). It reads only this
/// machine's own files (the installed file's identity, and once installed
/// its catalog for the project records), outside every lock (D1); the
/// project entries are read when the decision is written ([`Rebuild`]). A
/// restore whose Store is not on this machine cannot tell here.
pub(crate) fn settle(home: &Path, record: &StoreRecord, op: &Op) -> settle::Decided {
    let store_ref = record.store_ref()?;
    let machine = store_ref.machine()?;
    if !matches!(executor::plan(home, store_ref), Ok(Executor::Local)) {
        let why = format!("its Store is on machine {machine}, read only where the restore ran");
        return Ok(Decision::CannotTell(settle::busy(record.name(), op, &why)));
    }
    let Some(bucket) = op.args().get_text("bucket") else {
        return Ok(Decision::Before(settle::Settled::kept(record)));
    };
    let file = op.args().get_text("file").unwrap_or_else(|| record.name());
    let destination = paths::store_file(home, record.name());
    let state = settled_state(&destination, record, bucket, op)?;
    let left = if op.phase() != "check" || op.uncertain() {
        vec![settle::Leftover {
            kind: settle::Kind::RestoreStaging,
            on: machine.to_owned(),
            by: op.id().to_owned(),
            at: disk::now_ms(),
        }]
    } else {
        Vec::new()
    };
    let stopped = match state {
        InstallState::BeforeKnown => true,
        InstallState::BeforeUnknown => false,
        InstallState::After => {
            let identity = crate::admin::record::identity::identity_in(record)?;
            let (found_projects, found_sqlite) =
                restored::projects_in_diagnostic(&destination, &identity)?;
            let sqlite = (op.args().get_text("sqlite"))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or(found_sqlite);
            let projects = Rebuild {
                store: record.name().to_owned(),
                restored: Restored {
                    identity,
                    file: destination.clone(),
                    sqlite,
                },
                found: found_projects,
            };
            stage!("backup.restore", "SettleDecided", false);
            let record = match settled_link(record, bucket, file, op) {
                Some(link) => record.clone().with_link(bucket, &link),
                None => record.clone(),
            };
            return Ok(Decision::After(settle::Settled {
                record,
                left,
                projects: Some(projects),
            }));
        }
    };
    let message = super::ended::attempt_message_known(op, stopped);
    let link =
        StoreLink::with_attempt(record.link(bucket), file, intent::word(op.name()), &message);
    Ok(Decision::Before(settle::Settled {
        record: record.clone().with_link(bucket, &link),
        left,
        projects: None,
    }))
}
