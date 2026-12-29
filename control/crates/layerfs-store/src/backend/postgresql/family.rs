//! The PostgreSQL Store family's exclusive operation (#804 §5.2 step 1):
//! the counterpart of `sqlite::family::begin` and `settle` for a
//! PostgreSQL record. Under the home lock and the Store's lock the record
//! is re-read, the caller's `check` refuses or answers, the Store is found
//! idle and `op` is written, which refuses every later lease; then, past
//! the locks, this process's own open session of the Store is closed and,
//! under the locks once more, the Store is found idle again and this
//! process's lease is taken. The locks are held only for those checks and
//! record writes, never across a round trip.
use crate::admin::open::lease;
use crate::admin::record::store::{self, StoreKind, StoreRecord};
use crate::Related;
use layerfs_home::record::intent::{self, Op};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Writes `op` into PostgreSQL Store `name`'s record once `check` lets it
/// and nothing uses the Store; answers `check`'s answer. A sqlite record
/// is `InvalidInput`.
pub fn begin<T>(
    home_dir: &Path,
    name: &str,
    op: &Op,
    related: Related,
    stop: Option<&AtomicBool>,
    check: impl FnOnce(&StoreRecord) -> Result<T>,
) -> Result<T> {
    let lock = layerfs_home::lock::home::take_stoppable(home_dir, stop)?;
    let store = store::lock_stoppable(home_dir, name, stop)?;
    let record = StoreRecord::of(home_dir, name)?;
    if record.kind()? != StoreKind::Postgresql {
        return Err(refused(
            "InvalidInput",
            format!("Store {name} is not a PostgreSQL Store"),
        ));
    }
    let answer = check(&record)?;
    (related.store_idle)(home_dir, name)?;
    // the upgrade renews the login revision (#819 §8.7): a host worker
    // admits no PostgreSQL read while `op` stands, refuses calls admitted at
    // the old revision, and retires the sessions it held at it. A record
    // with no revision gets none: it stays on the direct route
    let replaced = record.login_revision().map(str::to_owned);
    let record = record.with(intent::FIELD, op.to_record().clone());
    let record = match replaced {
        Some(_) => record.with_new_login_revision()?,
        None => record,
    };
    record.write(home_dir)?;
    drop((store, lock));
    crate::admin::host_worker::postgresql::retire(home_dir, name, replaced.as_deref());
    Ok(answer)
}

/// After `op` is written: closes this process's own open session of
/// PostgreSQL Store `record` (`InUse` while a call runs on it), then, under
/// the locks, finds the Store idle once more and answers this process's
/// lease, taken there.
pub fn settle(
    home_dir: &Path,
    record: &StoreRecord,
    related: Related,
    stop: Option<&AtomicBool>,
) -> Result<lease::Lease> {
    let name = record.name();
    crate::admin::open::close::close(&record.postgresql_key(home_dir, name))?;
    let _lock = layerfs_home::lock::home::take_stoppable(home_dir, stop)?;
    let _store = store::lock_stoppable(home_dir, name, stop)?;
    if lease::held_here(home_dir, name) {
        return Err(refused(
            "InUse",
            format!("Store {name} is in use in this process"),
        ));
    }
    (related.store_idle)(home_dir, name)?;
    lease::hold_exclusive_locked(home_dir, name)
}
