//! Interrupted transfers publish only their own link, attempt and project
//! evidence. No bucket request or installation is replayed.
use crate::admin::record::intent;
use crate::admin::record::settle;
use crate::admin::record::store::StoreRecord;
use crate::admin::route::executor::{self, Executor};
use crate::admin::stage::stage;
use crate::backup::copy::guard::Verified;
use crate::backup::copy::link::StoreLink;
use crate::data::project::record::project::ProjectRecord;
use crate::data::project::record::restored::{self, records, Found, Restored};
use layerfs_home::disk::paths;
use layerfs_home::record::intent::Op;
use layerfs_home::record::settle::Reach;
use layerfs_home::reply::outcome::failed;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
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

// Only the staged file itself proves installation. Matching history or
// two absent identities cannot authorize a project index rebuild.
fn installed(destination: &Path, staged: Option<(u64, u64)>) -> Result<bool> {
    let Some(identity) = staged else {
        return Ok(false);
    };
    Ok(file_identity_if_exists(destination)? == Some(identity))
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

/// Record changes between catalog lookup and publication include a completed
/// Init, which has already dropped its live claim. Never delete that entry.
fn entries(home: &Path, store: &str) -> Result<Vec<(String, Option<Verified>)>> {
    paths::names(&paths::store_dir(home, store).join("project"))
        .map_err(failed)?
        .into_iter()
        .map(|name| {
            let path = paths::project_record(home, store, &name);
            let version = match std::fs::symlink_metadata(path) {
                Ok(meta) => Some(Verified::new(meta)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(failed(e)),
            };
            Ok((name, version))
        })
        .collect()
}

struct Rebuild {
    before: Vec<(String, Option<Verified>)>,
    store: String,
    restored: Restored,
    found: Vec<Found>,
}

impl Rebuild {
    /// Under the home lock, once [`Rebuild::refuse_live`] found no live
    /// operation in the way: writes the record of each restored project
    /// whose entry is not complete and removes the entries of projects the
    /// restored Store does not hold, as the restore itself does.
    fn write(&self, home: &Path) -> Result<()> {
        records(home, &self.store, &self.restored, &self.found)?
            .write(home)
            .map(drop)
    }

    /// Under the home lock, before [`Rebuild::write`]: when the write would
    /// rewrite or remove an entry a live operation holds, refuses `Busy`
    /// naming that operation, so `ended`, the restore's `op`, stays for a
    /// call after it ends (S3); a lease or mount then goes on
    /// (`settle::settle_dead`, #373 review F7).
    fn refuse_live(&self, home: &Path, ended: &Op) -> Result<()> {
        if !installed(&self.restored.file, staged_identity(ended.args()))? {
            return Err(settle::busy(
                &self.store,
                ended,
                "the installed Store changed",
            ));
        }
        let current = entries(home, &self.store)?;
        if self.before != current {
            return Err(settle::busy(
                &self.store,
                ended,
                "the project entries changed",
            ));
        }
        for (name, _) in current {
            let Some(entry) = ProjectRecord::read(home, &self.store, &name)? else {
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

/// Called for a dead transfer only. Compare the whole Store again before
/// publishing. The worker-close fence remains with the worker lease code.
pub(crate) fn recover(
    home: &Path,
    read: StoreRecord,
    op: &Op,
    reach: Reach,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Option<StoreRecord>> {
    let name = read.name();
    let restoring = op.name() == intent::RESTORE;
    let (record, projects) = if restoring {
        match plan(home, &read, op) {
            Err(error) if reach == Reach::Records && error.code == "Busy" => return Ok(Some(read)),
            result => result?,
        }
    } else {
        (super::ended::interrupted(&read, op), None)
    };
    let _home = if restoring {
        Some(layerfs_home::lock::home::take_stoppable(home, stop)?)
    } else {
        None
    };
    let _store = crate::admin::record::store::lock_stoppable(home, name, stop)?;
    let Some(now) = StoreRecord::read(home, name)? else {
        return Ok(None);
    };
    if now.op().is_none_or(|other| other.id() != op.id()) {
        return Ok(Some(now));
    }
    if now.to_record() != read.to_record() {
        return Err(layerfs_home::reply::outcome::refused(
            "Conflict",
            "Store changed during transfer recovery",
        ));
    }
    if let Some(projects) = projects {
        if let Err(error) = projects.refuse_live(home, op) {
            if reach == Reach::Records && error.code == "Busy" {
                return Ok(Some(now));
            }
            return Err(error);
        }
        projects.write(home)?;
    }
    let record = record.settle_op_as(op, "stopped", layerfs_home::disk::now_ms());
    record.write(home)?;
    Op::clear_ended_in_process(op.id());
    Ok(Some(record))
}

/// Only the staged inode proves replacement. Read the catalog outside locks.
fn plan(home: &Path, record: &StoreRecord, op: &Op) -> Result<(StoreRecord, Option<Rebuild>)> {
    let store_ref = record.store_ref()?;
    let machine = store_ref.machine()?;
    if !matches!(executor::plan(home, store_ref), Ok(Executor::Local)) {
        let why = format!("its Store is on machine {machine}, read only where the restore ran");
        return Err(settle::busy(record.name(), op, &why));
    }
    let Some(bucket) = op.args().get_text("bucket") else {
        return Ok((record.clone(), None));
    };
    let file = op.args().get_text("file").unwrap_or_else(|| record.name());
    let destination = paths::store_file(home, record.name());
    let staged = staged_identity(op.args());
    if installed(&destination, staged)? {
        let before = entries(home, record.name())?;
        let identity = crate::admin::record::identity::identity_in(record)?;
        let (found_projects, found_sqlite) =
            restored::projects_in_diagnostic(&destination, &identity)?;
        let sqlite = (op.args().get_text("sqlite"))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or(found_sqlite);
        let projects = Rebuild {
            before,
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
        return Ok((record, Some(projects)));
    }
    // Only an install with a recorded identity can rule out an uncertain rename.
    let stopped = !op.uncertain() || (staged.is_some() && op.phase() == "install");
    let message = super::ended::attempt_message_known(op, stopped);
    let link =
        StoreLink::with_attempt(record.link(bucket), file, intent::word(op.name()), &message);
    Ok((record.clone().with_link(bucket, &link), None))
}
