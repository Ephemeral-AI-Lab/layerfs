//! A doctor is read-only (stopfix J3, owner decision I1, 2026-12-07):
//! `store doctor` on a Store whose record holds a dead owner's `op` and
//! leftovers on this computer's machine settles nothing, deletes no byte,
//! rewrites no record and writes no `sweep.jsonl` line; it reports them
//! (`store.leftovers`, naming the call that settles and deletes them), and
//! that maintenance call still does. A doctor of a home or Store that does
//! not exist makes neither. Records and one real Store on this machine.
use layerfs_api::home::{paths, private_dir};
use layerfs_home::record::intent::Op;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::store::StoreRecord;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const STORE: &str = "shop";

static NEXT: AtomicU64 = AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-dro-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        (args.iter())
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|refusal| (refusal.code, refusal.message))
}

fn doctor(home: &Path, detail: bool) -> SdkValue {
    let args = [("store", t(STORE)), ("detail", SdkValue::Bool(detail))];
    call(home, "store.doctor", &args).unwrap_or_else(|e| panic!("store.doctor: {e:?}"))
}

/// What the fixture left on this machine, and the files a doctor must not touch.
struct Shop {
    home: PathBuf,
    /// The Store's record.
    record: PathBuf,
    /// An ended restore's folder (`restore_staging`).
    restore: PathBuf,
    /// A staged backup's two files (`backup_staged`).
    staged: [PathBuf; 2],
    /// The dead operation's id, when there is one.
    op: Option<String>,
}

impl Shop {
    /// Store `shop` on this computer's machine; with `op`, its record holds
    /// a dead owner's `store.upgrade`; with `left`, the leftovers an ended
    /// `backup.restore` and `backup.create` left on this machine, recorded
    /// and on disk.
    fn new(tag: &str, op: bool, left: bool) -> Self {
        let home = tempdir(tag);
        crate::root::made(&home);
        call(&home, "store.create", &[("name", t(STORE))]).unwrap();
        layerfs_api::close_idle(Duration::ZERO);
        let restore = home.join("store").join(".restore-00112233445566778899aabb");
        let staged = paths::store_dir(&home, STORE).join("backup.staging");
        let mut backup = paths::store_file(&home, STORE).into_os_string();
        backup.push(".backup");
        let dead = Op::begin("store.upgrade", "convert", SdkValue::Null)
            .unwrap()
            .unowned();
        let mut record = StoreRecord::read(&home, STORE).unwrap().unwrap();
        if op {
            record = record.with("op", dead.to_record().clone());
        }
        if left {
            private_dir(&restore).unwrap();
            std::fs::write(restore.join("lock"), b"").unwrap();
            std::fs::write(&staged, b"staged").unwrap();
            std::fs::write(&backup, b"backup").unwrap();
            let host = layerfs_home::names::HOST_MACHINE;
            let entry = |kind: &str| {
                SdkValue::map([
                    ("kind", t(kind)),
                    ("on", t(host)),
                    ("by", t(dead.id())),
                    ("at", SdkValue::Int(1_700_000_000_000)),
                ])
            };
            let entries = vec![entry("restore_staging"), entry("backup_staged")];
            record = record.with("leftovers", SdkValue::List(entries));
        }
        record.write(&home).unwrap();
        Shop {
            record: paths::store_record(&home, STORE),
            restore,
            staged: [staged, PathBuf::from(backup)],
            op: op.then(|| dead.id().to_owned()),
            home,
        }
    }

    /// The home's `sweep.jsonl`, as it is now (None when absent).
    fn sweep(&self) -> Option<Vec<u8>> {
        std::fs::read(self.home.join("log").join("sweep.jsonl")).ok()
    }

    /// The bytes the leftovers name.
    fn files(&self) -> [&PathBuf; 3] {
        [&self.restore, &self.staged[0], &self.staged[1]]
    }

    /// The Store's node in a long `store doctor` answer, when the walk
    /// checked it: a Store on a machine the walk finds unusable here (a
    /// Sandbox's `linux-host` with no daemon bundle) is `not_checked`, and
    /// the probe tests in `layerfs-inspect` cover the report instead.
    fn reported(&self, long: &SdkValue) -> Option<SdkValue> {
        if long.get_text("status") == Some("not_checked") && long.get("blocked_by").is_some() {
            crate::invariants::not_run(&format!(
                "store.leftovers report through the walk: the Store node is not_checked: {long:?}"
            ));
            return None;
        }
        Some(long.clone())
    }
}

impl Drop for Shop {
    fn drop(&mut self) {
        layerfs_api::close_idle(Duration::ZERO);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[test]
fn a_dead_operation_stays_for_the_maintenance_call_that_settles_it() {
    let shop = Shop::new("op", true, false);
    let before = std::fs::read(&shop.record).unwrap();
    doctor(&shop.home, false);
    let long = doctor(&shop.home, true);
    let record = StoreRecord::read(&shop.home, STORE).unwrap().unwrap();
    assert_eq!(
        record.op().map(|op| op.id().to_owned()),
        shop.op,
        "the doctor settled the dead op: {:?}",
        record.to_record()
    );
    assert!(
        record.field("last_op").is_none(),
        "{:?}",
        record.to_record()
    );
    assert_eq!(
        std::fs::read(&shop.record).unwrap(),
        before,
        "the doctor rewrote the Store's record"
    );
    if let Some(node) = shop.reported(&long) {
        assert_eq!(node.get_text("status"), Some("warning"), "{node:?}");
        assert_eq!(node.get_text("check"), Some("store.leftovers"), "{node:?}");
        let evidence = node.get("evidence").cloned().unwrap_or_default();
        let op = evidence.get("op").cloned().unwrap_or_default();
        assert_eq!(op.get_text("name"), Some("store.upgrade"), "{node:?}");
        assert_eq!(op.get_text("phase"), Some("convert"), "{node:?}");
        assert_eq!(
            evidence.get_text("settled_by"),
            Some("store.compact"),
            "{node:?}"
        );
        let why = node.get_text("no_fix_reason").unwrap_or_default();
        assert!(why.contains("layerfs store compact shop"), "{node:?}");
    }
}

#[test]
fn leftover_bytes_and_their_entries_stay_for_the_maintenance_call_that_deletes_them() {
    let shop = Shop::new("left", false, true);
    let before = std::fs::read(&shop.record).unwrap();
    doctor(&shop.home, false);
    let long = doctor(&shop.home, true);
    for path in shop.files() {
        assert!(path.exists(), "the doctor deleted {}", path.display());
    }
    assert_eq!(
        std::fs::read(&shop.record).unwrap(),
        before,
        "the doctor rewrote the Store's record (its leftovers)"
    );
    let record = StoreRecord::read(&shop.home, STORE).unwrap().unwrap();
    let kinds: Vec<String> = record.leftovers().into_iter().map(|l| l.kind).collect();
    assert_eq!(kinds, ["restore_staging", "backup_staged"], "{kinds:?}");
    if let Some(node) = shop.reported(&long) {
        assert_eq!(node.get_text("check"), Some("store.leftovers"), "{node:?}");
        let evidence = node.get("evidence").cloned().unwrap_or_default();
        let Some(SdkValue::List(rows)) = evidence.get("leftovers") else {
            panic!("no leftovers in {node:?}");
        };
        let shown: Vec<&str> = rows.iter().filter_map(|r| r.get_text("kind")).collect();
        assert_eq!(shown, ["restore_staging", "backup_staged"], "{node:?}");
        assert!(rows.iter().all(|r| r.get("size").is_some()), "{node:?}");
        assert_eq!(
            evidence.get_text("cleaned_by"),
            Some("store.compact"),
            "{node:?}"
        );
        assert!(
            evidence.get("op").is_some_and(|op| *op == SdkValue::Null),
            "{node:?}"
        );
    }
}

#[test]
fn the_doctor_writes_no_sweep_line() {
    let shop = Shop::new("sweep", true, true);
    let before = shop.sweep();
    doctor(&shop.home, false);
    doctor(&shop.home, true);
    assert_eq!(
        shop.sweep(),
        before,
        "the doctor wrote sweep.jsonl: {:?}",
        shop.sweep()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    );
}

#[test]
fn a_doctor_of_a_missing_home_or_store_makes_neither() {
    let root = tempdir("nohome");
    let answer = call(&root, "store.doctor", &[("store", t(STORE))]);
    assert!(answer.is_err(), "{answer:?}");
    assert!(!root.exists(), "the doctor made {}", root.display());

    let home = tempdir("nostore");
    crate::root::made(&home);
    let refused = call(&home, "store.doctor", &[("store", t(STORE))]).unwrap_err();
    assert_eq!(refused.0, "NotFound", "{refused:?}");
    assert!(
        !paths::store_dir(&home, STORE).exists(),
        "the doctor made Store {STORE}'s folder"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_maintenance_call_the_doctor_names_settles_and_deletes() {
    let shop = Shop::new("compact", true, true);
    doctor(&shop.home, true);
    call(&shop.home, "store.compact", &[("store", t(STORE))])
        .unwrap_or_else(|e| panic!("store.compact: {e:?}"));
    let record = StoreRecord::read(&shop.home, STORE).unwrap().unwrap();
    assert!(record.op().is_none(), "{:?}", record.to_record());
    let last = record.field("last_op").cloned().unwrap_or_default();
    assert_eq!(last.get_text("name"), Some("store.upgrade"), "{last:?}");
    assert_eq!(last.get_text("outcome"), Some("stopped"), "{last:?}");
    assert!(record.leftovers().is_empty(), "{:?}", record.to_record());
    for path in shop.files() {
        assert!(!path.exists(), "store.compact left {}", path.display());
    }
}
