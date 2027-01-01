//! Load (#509): download the remote Store file `FILE` to a temporary
//! sibling of the new Store (on its filesystem), verify its sha256 (and
//! each piece's), bring it to the latest format with the chain `store
//! upgrade` runs (#804; a format the chain does not take, such as schema
//! version 1, is refused in the engine's words), check it opens with the
//! binding the remote file records,
//! then link it into place, so a Store that appeared meanwhile is never
//! replaced.
//!
//! Like the sealed-Store install (`install.rs`), the destination must pass
//! the kernel guard and the installer must be the daemons' user. One
//! attempt: a failure keeps the temporary file it left, named in its report.
//!
//! The downloaded Store's history heads digest is read before it is
//! installed (#506 E2). Progress (#506 E4) reports `download` (bytes
//! received), `verify` and `install`.
use crate::backup::bucket::pieces;
use crate::backup::bucket::registry::store_object;
use crate::backup::bucket::{progress, Driver, RemoteError};
use crate::backup::copy::guard::{exists, refuse_open, sidecar, Verified, SIDECARS};
use crate::backup::copy::heads::heads;
use crate::backup::copy::object::BINDING;
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::store::install::{paths, prepare};
use layerfs_store_service::store::open::open_store_observed;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// What a load installed: a new Store and the binding it opens with.
#[derive(Debug)]
pub struct Loaded {
    /// The Store's binding key, read from the remote copy.
    pub binding: Vec<u8>,
    pub bytes: u64,
    pub sha256: [u8; 32],
    pub pieces: u64,
    /// The installed Store's history heads digest, when it could be read.
    pub heads: Option<[u8; 32]>,
    /// The SQLite version that wrote the remote copy, as its push recorded
    /// it (`layerfs-sqlite`); `None` when the copy carries none.
    pub sqlite: Option<String>,
    /// What the format chain did to the copy before it was opened (#804):
    /// `upgraded` with its steps, or `current`.
    pub upgrade: layerfs_persistence::upgrade::UpgradeReport,
}

/// A failed load: its cause and the temporary file it left, if any.
/// `stopped` is true only when the failure is the stop's own refusal (a
/// stop check, a transfer the stop ended, the format chain stopped); a
/// load that fails for its own reason after a stop keeps that reason (D4).
#[derive(Debug)]
pub struct PullFailure {
    pub cause: String,
    pub left: Option<PathBuf>,
    pub stopped: bool,
}

/// Why the load failed, and whether that was the stop's own refusal.
struct Cause {
    text: String,
    stopped: bool,
}

impl Cause {
    /// The stop's own refusal.
    fn stop(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            stopped: true,
        }
    }

    /// A bucket request's failure: [`RemoteError::Stopped`] is the stop's.
    fn remote(error: RemoteError) -> Self {
        Self {
            stopped: matches!(error, RemoteError::Stopped),
            text: error.to_string(),
        }
    }
}

impl From<String> for Cause {
    fn from(text: String) -> Self {
        Self {
            text,
            stopped: false,
        }
    }
}

impl std::fmt::Display for PullFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Store load: {}", self.cause)?;
        if let Some(left) = &self.left {
            write!(f, " (left {})", left.display())?;
        }
        Ok(())
    }
}

/// Loads the remote Store file `file` from `driver` into the new Store
/// `destination`, which must not exist. The binding comes from the remote
/// file (recorded by push); `cursor_key` is the new Store's own cursor
/// authority, held by its caller as for any Store. A Store that appears at
/// `destination` meanwhile is never replaced.
pub fn load(
    driver: &dyn Driver,
    file: &str,
    destination: &Path,
    cursor_key: [u8; 32],
) -> Result<Loaded, PullFailure> {
    fetch(driver, file, destination, cursor_key, true).map(|(loaded, _)| loaded)
}

/// Runs the format chain on the private download at `path`, which no one
/// else has open: a current copy is left as it is; a refusal is the
/// engine's text, and a stop the stop's own refusal.
fn upgrade_download(path: &Path) -> Result<layerfs_persistence::upgrade::UpgradeReport, Cause> {
    use layerfs_persistence::upgrade::{upgrade_sqlite, UpgradeError, UpgradeRequest};
    let cancel = progress::stop_flag()
        .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let request = UpgradeRequest {
        cancel: &cancel,
        failpoint: None,
    };
    upgrade_sqlite(path, &request, &mut |_| {}).map_err(|error| match error {
        UpgradeError::Unsupported(why) => {
            format!("the pulled Store cannot be restored: {why}").into()
        }
        UpgradeError::InUse(why)
        | UpgradeError::Busy(why)
        | UpgradeError::Failed(why)
        | UpgradeError::Unreachable(why)
        | UpgradeError::Unknown(why) => {
            format!("the pulled Store could not be brought to the latest format: {why}").into()
        }
        UpgradeError::Stopped => Cause::stop("the pulled Store's upgrade was stopped"),
    })
}

/// The remote copy's recorded SQLite version, if its upload recorded one.
fn remote_sqlite(metadata: &crate::backup::bucket::Metadata) -> Option<String> {
    metadata
        .get(crate::backup::copy::object::SQLITE_VERSION)
        .filter(|version| !version.is_empty())
        .cloned()
}

/// The remote copy's recorded binding, if its upload recorded one.
fn remote_binding(metadata: &crate::backup::bucket::Metadata) -> Result<Option<Vec<u8>>, String> {
    let Some(text) = metadata.get(BINDING) else {
        return Ok(None);
    };
    let digits = text.as_bytes();
    let value = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    if digits.len() % 2 != 0 {
        return Err(format!("the remote Store's {BINDING} is malformed"));
    }
    digits
        .chunks(2)
        .map(|pair| Some((value(pair[0])? << 4) | value(pair[1])?))
        .collect::<Option<Vec<u8>>>()
        .map(Some)
        .ok_or_else(|| format!("the remote Store's {BINDING} is malformed"))
}

/// Downloads, verifies, opens and installs a new Store. A replacement
/// reports install itself, once it can identify the verified download.
pub(crate) fn fetch(
    driver: &dyn Driver,
    name: &str,
    destination: &Path,
    cursor_key: [u8; 32],
    report_install: bool,
) -> Result<(Loaded, fs::File), PullFailure> {
    let mut left = None;
    let result = (|| -> Result<_, Cause> {
        let text = |error: io::Error| error.to_string();
        let object = store_object(name)?;
        // as install_local: the Store's own directory (`0700` when absent),
        // the Store file guarded; a refusal reclaims only an empty directory
        // this call made
        prepare(destination)?;
        let (target, _) = paths(destination).map_err(text)?;
        if exists(&target).map_err(text)? {
            return Err(format!(
                "a Store exists at {}; a load makes a new Store",
                target.display()
            )
            .into());
        }
        refuse_open(&target)?;
        // the file's recorded binding
        let stat = driver
            .stat(&object)
            .map_err(Cause::remote)?
            .ok_or_else(|| format!("no Store {name} on the remote: remote file missing"))?;
        let binding = remote_binding(&stat.metadata)?.ok_or_else(|| {
            format!("the remote Store {name} records no {BINDING}; back it up again to load it")
        })?;
        let temporary = sidecar(&target, ".pulling");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(text)?;
        left = Some(temporary.clone());
        let moved = pieces::download(driver, &object, &mut file).map_err(Cause::remote)?;
        file.flush().map_err(text)?;
        // Keep the downloaded inode alive until the caller has published
        // it. A substituted path cannot reuse its inode during verification.
        if progress::stopped() {
            return Err(Cause::stop("stopped"));
        }
        // The verified bytes must open as this Store before they are
        // installed; closing it removes the sidecars it created.
        let pin = || Verified::new(file.metadata().map_err(text)?).map_err(|e| e.message);
        let check = |expected| -> Result<(), Cause> {
            let current = Verified::new(fs::symlink_metadata(&temporary).map_err(text)?)
                .map_err(|e| e.message)?;
            if current != expected {
                return Err("the downloaded Store changed during progress"
                    .to_owned()
                    .into());
            }
            Ok(())
        };
        let downloaded = pin()?;
        progress::begin("verify", None);
        if progress::stopped() {
            return Err(Cause::stop("stopped"));
        }
        // a copy of an older format is brought to the latest on this
        // private download first, by the chain `store upgrade` runs (#804);
        // one the chain does not take (schema version 1, a newer build's)
        // is refused in the engine's words
        check(downloaded)?;
        refuse_open(&temporary)?;
        let upgrade = upgrade_download(&temporary)?;
        if progress::stopped() {
            return Err(Cause::stop("stopped"));
        }
        let opened = open_store_observed(
            PersistenceConfig::sqlite(&temporary)
                .with_sqlite_profile(SqlitePersistenceProfile::Normal),
            &binding,
            cursor_key,
            1,
            64 * 1024,
            ReservationBlocks::default(),
        )
        .map_err(|error| format!("the pulled Store does not open: {error}"))?;
        drop(opened);
        let digest = heads(&temporary).ok();
        for suffix in SIDECARS {
            if exists(&sidecar(&temporary, suffix)).map_err(text)? {
                return Err(format!("the pulled Store kept its {suffix} after closing").into());
            }
        }
        let verified = pin()?;
        if report_install {
            progress::begin("install", None);
        }
        if progress::stopped() {
            return Err(Cause::stop("stopped"));
        }
        let _store_x =
            crate::backend::drain::store_x_guard(&target).map_err(|r| Cause::from(r.message))?;
        check(verified)?;
        refuse_open(&temporary)?;
        refuse_open(&target)?;
        crate::backend::drain::remove_lock_sidecar(&temporary)
            .map_err(|error| Cause::from(error.to_string()))?;
        // a link fails if anything appeared at the target: never replaced
        fs::hard_link(&temporary, &target).map_err(|error| {
            format!(
                "the new Store {} could not be placed: {error}",
                target.display()
            )
        })?;
        left = None;
        fs::remove_file(&temporary).map_err(|error| {
            format!(
                "the Store is installed at {}, but its temporary name {} remains: {error}",
                target.display(),
                temporary.display()
            )
        })?;
        Ok((
            Loaded {
                binding,
                bytes: moved.bytes,
                sha256: moved.sha256,
                pieces: moved.pieces,
                heads: digest,
                sqlite: remote_sqlite(&stat.metadata),
                upgrade,
            },
            file,
        ))
    })();
    result.map_err(|cause| PullFailure {
        stopped: cause.stopped,
        cause: cause.text,
        left: left.clone(),
    })
}
