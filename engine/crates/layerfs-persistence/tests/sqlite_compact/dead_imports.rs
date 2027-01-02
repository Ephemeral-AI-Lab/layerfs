//! layerfs-project#544: a compaction drops the label of an import that is
//! over: an `uncertain` one, which nothing else settles, so it would block
//! every compaction, and a live one whose process is proven gone. All other
//! labels keep their rules.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::compact::{create_store, create_with, reopen, request, whole_file};
use crate::support::stack;
use layerfs_history::{GcIntent, GcIntentKind, GcScopeKind, HistoryCatalog, HistoryError};
use layerfs_persistence::{CompactPath, SqliteAcquisitionSchema, SqliteHandles, SqlitePackLayout};
use std::path::Path;

/// The PID namespace of this process, as an owner token ends with it: Linux
/// names one, macOS none.
fn namespace() -> String {
    match std::fs::read_link("/proc/self/ns/pid") {
        Ok(link) => {
            let link = link.to_str().unwrap();
            format!("@ns:{}", &link["pid:[".len()..link.len() - 1])
        }
        Err(_) => String::new(),
    }
}

fn boot(id: u128) -> String {
    format!("boot:{id:032x}:test")
}

fn here() -> u128 {
    layerfs_os::process::boot().unwrap()
}

/// A pid above every kernel's limit, so no process has it.
fn gone() -> String {
    format!("pid:{}@0{}", i32::MAX, namespace())
}

/// An import's label of the process `runtime` on `boot`.
fn import(tag: u8, runtime: Option<&str>, boot: Option<&str>) -> GcIntent {
    let (kind, scope) = (GcIntentKind::Init, GcScopeKind::Project);
    GcIntent::shared([tag; 16], kind, scope, stack(tag).as_slice()).owned(runtime, boot)
}

fn register(path: &Path, handles: &SqliteHandles, label: &GcIntent, uncertain: bool) {
    handles.history.gc_register(label).unwrap();
    if uncertain {
        crate::legacy(path, &label.op_id, "uncertain", "");
    }
}

/// The labels left, as `kind state`, in op order.
fn labels(path: &Path) -> Vec<String> {
    let connection = rusqlite::Connection::open(path).unwrap();
    let mut statement = connection
        .prepare("SELECT kind || ' ' || state FROM gc_intent ORDER BY op_id")
        .unwrap();
    let rows = statement.query_map([], |row| row.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

/// A process that is gone, also when its boot id could not be read, and one
/// whose pid now belongs to a process that started at another time.
#[test]
fn a_dead_imports_label_goes_also_when_it_is_uncertain() {
    let runtime = format!("pid:{}@1{}", std::process::id(), namespace());
    let owners = [
        (gone(), boot(here())),
        (gone(), "boot:unknown:test".to_owned()),
        (runtime, boot(here().wrapping_add(1))),
    ];
    for (runtime, boot) in &owners {
        for rebuild in [false, true] {
            let (_temp, handles, path) = create_store();
            for (tag, uncertain) in [(1, false), (2, true)] {
                let label = import(tag, Some(runtime), Some(boot));
                register(&path, &handles, &label, uncertain);
            }
            assert_eq!(labels(&path), ["init live", "init uncertain"]);
            let expected = match rebuild {
                true => CompactPath::Rebuild,
                false => CompactPath::None,
            };
            if rebuild {
                whole_file(&handles, b"a pack no root reaches");
            }
            let receipt = handles.compact(&request(9)).unwrap();
            assert_eq!(receipt.path, expected);
            assert_eq!(labels(&path), [""; 0]);
        }
    }
}

/// Another boot does not prove the owner of a live label dead. It may run in a
/// container with a boot id of its own, so its label goes only when the Store is
/// rebuilt, as every dead one's does. macOS has no PID namespace to tell the
/// two apart.
#[test]
#[cfg(target_os = "linux")]
fn a_live_label_of_another_boot_goes_only_with_a_rebuild() {
    let runtime = "pid:1@1@ns:4000000000";
    let boot = boot(here().wrapping_add(1));
    for rebuild in [false, true] {
        let (_temp, handles, path) = create_store();
        for (tag, uncertain) in [(1, false), (2, true)] {
            let label = import(tag, Some(runtime), Some(&boot));
            register(&path, &handles, &label, uncertain);
        }
        if rebuild {
            whole_file(&handles, b"a pack no root reaches");
        }
        handles.compact(&request(9)).unwrap();
        let left: &[&str] = if rebuild { &[] } else { &["init live"] };
        assert_eq!(labels(&path), left);
    }
}

/// Neither a live owner nor one that is not proven dead loses a live label. An
/// uncertain one goes whoever owns it: that import gave up, and no command
/// would clear it.
#[test]
fn an_import_that_is_not_proven_dead_keeps_only_a_live_label() {
    let own = format!("pid:{}@0{}", std::process::id(), namespace());
    let elsewhere = format!("pid:{}@0@ns:4000000000", i32::MAX);
    let this_boot = boot(here());
    let mut owners = vec![
        ("a live process", Some(own.as_str()), Some(&*this_boot)),
        ("no evidence", None, None),
        ("an unknown boot", Some(&own), Some("boot:unknown")),
        ("neither known", Some(&elsewhere), Some("boot:unknown")),
        ("another namespace", Some(&elsewhere), Some(&*this_boot)),
    ];
    let bare = format!("pid:{}@0", i32::MAX);
    if cfg!(target_os = "linux") {
        owners.push(("no namespace", Some(&bare), Some(&*this_boot)));
    }
    for (what, runtime, boot) in owners {
        let (_temp, handles, path) = create_store();
        register(&path, &handles, &import(1, runtime, boot), true);
        let receipt = handles.compact(&request(9)).unwrap();
        assert_eq!(receipt.path, CompactPath::None, "{what}");
        assert_eq!(labels(&path), [""; 0], "{what}");

        let (_temp, handles, path) = create_store();
        register(&path, &handles, &import(1, runtime, boot), false);
        let refused = handles.compact(&request(9)).unwrap_err();
        assert!(
            matches!(&refused, HistoryError::BusyOp(state) if state.kind == GcIntentKind::Init),
            "{what}: {refused:?}"
        );
        assert_eq!(labels(&path), ["init live"], "{what}");
        // Its own release still ends it.
        let handles = reopen(&path);
        handles.history.gc_release(&[1; 16]).unwrap();
        let receipt = handles.compact(&request(10)).unwrap();
        assert_eq!(receipt.path, CompactPath::None, "{what}");
    }
}

/// The rows of an older import go with its label, also when that label stays
/// for a rebuild because the machine has restarted since. They stay beside the
/// label of an import that may live: they may be its own.
#[test]
fn an_older_imports_rows_stay_while_an_import_may_live() {
    let (_temp, handles, path) =
        create_with(SqlitePackLayout::GroupRows, SqliteAcquisitionSchema::Tables);
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(&crate::old_import::rows(false, [3; 16], 4))
        .unwrap();
    let rows = || {
        crate::old_import::TABLES.map(|table| {
            let count = format!("SELECT count(*) FROM {table}");
            raw.query_row(&count, [], |row| row.get::<_, i64>(0))
                .unwrap()
        })
    };
    let own = format!("pid:{}@0{}", std::process::id(), namespace());
    register(
        &path,
        &handles,
        &import(3, Some(&own), Some(&boot(here()))),
        false,
    );
    let refused = handles.compact(&request(9)).unwrap_err();
    assert!(matches!(refused, HistoryError::BusyOp(_)), "{refused:?}");
    assert_eq!(rows(), [1, 5, 4]);

    let handles = reopen(&path);
    crate::legacy(&path, &[3; 16], "uncertain", "");
    let receipt = handles.compact(&request(10)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(rows(), [0; 3]);

    raw.execute_batch(&crate::old_import::rows(false, [4; 16], 4))
        .unwrap();
    assert_eq!(rows(), [1, 5, 4]);
    let handles = reopen(&path);
    let elsewhere = match cfg!(target_os = "linux") {
        true => "pid:1@1@ns:4000000000",
        false => "pid:1@1",
    };
    let earlier = boot(here().wrapping_add(1));
    register(
        &path,
        &handles,
        &import(4, Some(elsewhere), Some(&earlier)),
        false,
    );
    let receipt = handles.compact(&request(11)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(rows(), [0; 3]);
}

/// An uncertain label of another kind stays, however dead its owner is, and
/// so does the `done` label of an import, the operator's audit.
#[test]
fn labels_of_other_kinds_and_settled_imports_stay() {
    let boot = boot(here());
    for kind in [
        GcIntentKind::Mount,
        GcIntentKind::Merge,
        GcIntentKind::Removal,
        GcIntentKind::Compaction,
    ] {
        let (_temp, handles, path) = create_store();
        register(
            &path,
            &handles,
            &import(1, Some(&gone()), Some(&boot)),
            true,
        );
        crate::legacy(&path, &[1; 16], "done", "op");
        register(
            &path,
            &handles,
            &import(2, Some(&gone()), Some(&boot)),
            true,
        );
        let sql = "UPDATE gc_intent SET kind=?1 WHERE state='uncertain'";
        let raw = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(raw.execute(sql, [kind.as_str()]).unwrap(), 1);
        drop(raw);
        let refused = handles.compact(&request(9)).unwrap_err();
        assert!(
            matches!(&refused, HistoryError::Unresolved(state) if state.kind == kind),
            "{refused:?}"
        );
        let state = format!("{} uncertain", kind.as_str());
        assert_eq!(labels(&path), ["init done".to_owned(), state]);
    }
}
