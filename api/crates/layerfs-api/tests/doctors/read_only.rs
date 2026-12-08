//! Every doctor is read-only (stopfix J3, owner decision I1, 2026-12-07;
//! [Doctor](docs/architecture/control/doctor/README.md): "Neither changes
//! anything"): on a home whose records hold dead owners' operations (a
//! machine's, a Sandbox's, a Store's with leftovers on this machine, a
//! project's), no doctor, short or long, one level or `--full`, adds,
//! removes or rewrites a file under the home, whatever it answers. A
//! doctor that answers without probing (a refusal, or a root that is
//! `not_checked`) holds that trivially: the test says so in a `NOT_RUN`
//! line past the harness, one per such doctor, so a run shows how many of
//! them were really read-only checks (layerfs-project#373 N5).
use crate::nodes::{call, short, t, FULL};
use layerfs_api::home::{paths, private_dir, write_record};
use layerfs_home::record::intent::Op;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::store::StoreRecord;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-doctor-ro-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A dead owner's `op`: `name` at `phase`, its outcome not known.
fn dead(name: &str, phase: &str) -> SdkValue {
    let op = Op::begin(name, phase, SdkValue::Null).unwrap();
    op.unowned().as_uncertain().to_record().clone()
}

/// Every file and folder under `dir`: its bytes (None for a folder, a
/// link or what cannot be read). The home's `trace/` folder is left out:
/// every call, a doctor's too, appends its line to the call trace there,
/// which is telemetry, not a record or a leftover.
fn files(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(next) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path == dir.join("trace") {
                continue;
            }
            let kind = entry.file_type().ok();
            if kind.is_some_and(|kind| kind.is_dir()) {
                todo.push(path.clone());
                found.insert(path, None);
            } else {
                let bytes = kind
                    .filter(|kind| kind.is_file())
                    .and_then(|_| std::fs::read(&path).ok());
                found.insert(path, bytes);
            }
        }
    }
    found
}

/// The home: Store `shop` on this machine with a dead `store.upgrade` and
/// the leftovers an ended restore and backup left here; project
/// `shop/torn` whose `project.init` died; machine `box` whose start died,
/// with Sandbox `sb` on it whose create died.
fn home() -> PathBuf {
    let home = tempdir("all");
    crate::root::made(&home);
    short(&home, "store.create", &[("name", t("shop"))]);
    layerfs_api::close_idle(Duration::ZERO);
    let restore = home.join("store").join(".restore-00112233445566778899aabb");
    private_dir(&restore).unwrap();
    std::fs::write(restore.join("lock"), b"").unwrap();
    std::fs::write(paths::store_dir(&home, "shop").join("backup.staging"), b"s").unwrap();
    let host = layerfs_home::names::HOST_MACHINE;
    let entry = |kind: &str| {
        SdkValue::map([
            ("kind", t(kind)),
            ("on", t(host)),
            ("by", t("op-dead")),
            ("at", SdkValue::Int(1)),
        ])
    };
    let left = vec![entry("restore_staging"), entry("backup_staged")];
    (StoreRecord::read(&home, "shop").unwrap().unwrap())
        .with("op", dead("store.upgrade", "convert"))
        .with("leftovers", SdkValue::List(left))
        .write(&home)
        .unwrap();
    private_dir(&paths::project_dir(&home, "shop", "torn")).unwrap();
    let project = SdkValue::map([("name", t("torn")), ("op", dead("project.init", "send"))]);
    write_record(&paths::project_record(&home, "shop", "torn"), &project).unwrap();
    let machine = SdkValue::map([
        ("name", t("box")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-test-box")),
        ("state", t("running")),
        ("op", dead("machine.start", "boot")),
    ]);
    write_record(&paths::machine_record(&home, "box"), &machine).unwrap();
    let sandbox = SdkValue::map([
        ("layout", SdkValue::Int(4)),
        ("name", t("sb")),
        ("id", t("sb")),
        ("machine", t("box")),
        ("platform", t("lima")),
        ("runtime", t("namespaces")),
        ("backend", t("namespaces")),
        ("op", dead("sandbox.create", "start")),
    ]);
    write_record(&paths::sandbox_record(&home, "sb"), &sandbox).unwrap();
    home
}

/// Without the `machine` feature the host machine's doctor answers `error`,
/// every Store below it is `not_checked`, and no doctor opens the Store
/// file: the test would pass having checked nothing, so it is ignored there.
#[test]
#[cfg_attr(
    not(feature = "machine"),
    ignore = "needs the `machine` feature: without it no doctor opens the Store"
)]
fn no_doctor_writes_or_deletes_anything_under_the_home() {
    let home = home();
    let detail = ("detail", SdkValue::Bool(true));
    let doctors: [(&str, Vec<(&str, SdkValue)>); 7] = [
        ("home.doctor", vec![FULL, detail.clone()]),
        ("home.doctor", vec![]),
        (
            "machine.doctor",
            vec![("machine", t("box")), FULL, detail.clone()],
        ),
        (
            "machine.doctor",
            vec![("machine", t(layerfs_home::names::HOST_MACHINE)), FULL],
        ),
        (
            "store.doctor",
            vec![("store", t("shop")), FULL, detail.clone()],
        ),
        (
            "sandbox.doctor",
            vec![("sandbox", t("sb")), FULL, detail.clone()],
        ),
        ("project.doctor", vec![("project", t("shop/torn")), detail]),
    ];
    let before = files(&home);
    for (name, args) in doctors {
        let (answer, _) = call(&home, name, &args);
        layerfs_api::close_idle(Duration::ZERO);
        if name == "store.doctor" {
            let status = answer
                .as_ref()
                .ok()
                .and_then(|root| root.get_text("status"));
            assert!(
                status.is_some_and(|status| status != "not_checked"),
                "store.doctor did not open the Store, so nothing here was checked: {answer:?}"
            );
        }
        let now = files(&home);
        let changed: Vec<&PathBuf> = (before.keys().chain(now.keys()))
            .filter(|path| before.get(*path) != now.get(*path))
            .collect();
        assert!(
            changed.is_empty(),
            "{name} {args:?} changed {changed:?} (answer {answer:?})"
        );
        let unprobed = match &answer {
            Err(why) => Some(why.clone()),
            Ok(report) => (report.get_text("status") == Some("not_checked"))
                .then(|| format!("its root is not_checked: {report:?}")),
        };
        if let Some(why) = unprobed {
            let case = std::thread::current().name().unwrap_or("?").to_owned();
            let _ = writeln!(
                std::io::stderr(),
                "NOT_RUN {case}: {name} {args:?} answered without probing ({why})"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&home);
}
