//! The project probe (layerfs-project#227 §2.3, §8.1): `project.record`,
//! `project.listed` and `project.manifest` (Ephemeral-AI-Lab/layerfs#749)
//! with their status, message, evidence and `no_fix_reason`, on a home
//! with a real sqlite Store on `native` and hand-written project records.
use crate::probe_store::store_holders::{native_store, probe, t, Home};
use layerfs_home::disk::{paths, read_record, with_field, write_entity};
use layerfs_home::record::intent::Op;
use layerfs_inspect::doctor::probe::project::NO_MANIFEST_FIX;
use layerfs_inspect::doctor::verdict::{Reason, Status, Verdict};
use layerfs_inspect::node::kind::Kind;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

fn project(home: &Path, name: &str) -> Verdict {
    probe(home, Kind::Project, name)
}

/// A finding of `check` with `status`, no remedy and a reason why.
fn unfixed(verdict: &Verdict, status: Status, check: &str) {
    assert_eq!(verdict.status, status, "{verdict:?}");
    assert_eq!(verdict.check, Some(check), "{verdict:?}");
    assert!(verdict.message.is_some(), "{verdict:?}");
    assert!(verdict.remedy.is_none(), "{verdict:?}");
    if status == Status::Error {
        let reason = verdict.no_fix_reason.as_deref().expect("no_fix_reason");
        assert!(
            !reason.contains("no other call repairs"),
            "stale no_fix_reason wording: {verdict:?}"
        );
    }
}

/// Project `app`'s record with only the fields a worker Init left on the
/// home before Ephemeral-AI-Lab/layerfs#751: no `manifest`, no `installed`.
fn without_manifest(home: &Path) {
    let path = paths::project_record(home, "s", "app");
    let record = read_record(&path).unwrap().unwrap();
    let SdkValue::Map(fields) = record else {
        panic!("a record map")
    };
    let kept = fields
        .into_iter()
        .filter(|(name, _)| name != "manifest" && name != "installed")
        .collect();
    write_entity(&path, &SdkValue::Map(kept)).unwrap();
}

#[test]
fn a_project_with_its_record_listed_and_complete_is_ok() {
    let home = Home::new("project-ok");
    if !native_store(&home.root, "s") {
        return;
    }
    assert_eq!(project(&home.root, "s/app"), Verdict::ok());
}

#[test]
fn a_record_that_cannot_be_read_fails_with_its_code_and_no_remedy() {
    let home = Home::new("project-unreadable");
    if !native_store(&home.root, "s") {
        return;
    }
    std::fs::write(paths::project_record(&home.root, "s", "app"), b"not json").unwrap();
    let verdict = project(&home.root, "s/app");
    unfixed(&verdict, Status::Error, "project.record");
    assert!(verdict.evidence.get_text("code").is_some(), "{verdict:?}");
}

#[test]
fn a_project_neither_recorded_nor_listed_fails_its_record() {
    let home = Home::new("project-none");
    if !native_store(&home.root, "s") {
        return;
    }
    let verdict = project(&home.root, "s/ghost");
    unfixed(&verdict, Status::Error, "project.record");
    assert_eq!(
        verdict.evidence.get("recorded"),
        Some(&SdkValue::Bool(false))
    );
}

#[test]
fn a_project_the_store_lists_but_the_home_does_not_record_is_a_notice() {
    let home = Home::new("project-stray");
    if !native_store(&home.root, "s") {
        return;
    }
    std::fs::remove_file(paths::project_record(&home.root, "s", "app")).unwrap();
    let verdict = project(&home.root, "s/app");
    unfixed(&verdict, Status::Notice, "project.listed");
    assert_eq!(verdict.evidence.get("listed"), Some(&SdkValue::Bool(true)));
    assert_eq!(
        verdict.evidence.get("recorded"),
        Some(&SdkValue::Bool(false))
    );
}

/// A record the Store does not list is a notice, but a manifest missing
/// too is an error, which outranks it (one verdict per node).
#[test]
fn an_unlisted_record_without_a_manifest_answers_the_manifest() {
    let home = Home::new("project-unlisted");
    if !native_store(&home.root, "s") {
        return;
    }
    write_entity(
        &paths::project_record(&home.root, "s", "ghost"),
        &SdkValue::map([
            ("v", SdkValue::Int(layerfs_home::disk::RECORD_VERSION)),
            ("name", t("ghost")),
            ("stack", t(&"ab".repeat(32))),
        ]),
    )
    .unwrap();
    let verdict = project(&home.root, "s/ghost");
    unfixed(&verdict, Status::Error, "project.manifest");
}

/// Ephemeral-AI-Lab/layerfs#749: a record without its manifest is an error
/// with no remedy: no call restores it.
#[test]
fn a_record_without_its_manifest_fails_the_manifest_with_no_remedy() {
    let home = Home::new("project-749");
    if !native_store(&home.root, "s") {
        return;
    }
    without_manifest(&home.root);
    let verdict = project(&home.root, "s/app");
    unfixed(&verdict, Status::Error, "project.manifest");
    assert_eq!(verdict.no_fix_reason.as_deref(), Some(NO_MANIFEST_FIX));
    assert_eq!(verdict.evidence.get_text("on"), Some("home"));
}

#[test]
fn a_running_init_is_not_checked_busy() {
    let home = Home::new("project-busy");
    if !native_store(&home.root, "s") {
        return;
    }
    let path = paths::project_record(&home.root, "s", "app");
    let record = read_record(&path).unwrap().unwrap();
    let op = Op::begin(
        layerfs_store::data::project::record::intent::INIT,
        "copy",
        SdkValue::Null,
    )
    .unwrap();
    write_entity(&path, &with_field(record, "op", op.to_record().clone())).unwrap();
    let verdict = project(&home.root, "s/app");
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    assert_eq!(verdict.check, Some("project.record"));
    assert_eq!(verdict.reason, Some(Reason::Busy));
}

#[test]
fn an_unresolved_init_points_to_rerunning_init_and_not_only_delete() {
    let home = Home::new("project-unresolved-init");
    if !native_store(&home.root, "s") {
        return;
    }
    let path = paths::project_record(&home.root, "s", "app");
    let record = read_record(&path).unwrap().unwrap();
    let dead_init = SdkValue::map([
        ("id", t("op-init-dead")),
        (
            "name",
            t(layerfs_store::data::project::record::intent::INIT),
        ),
        ("phase", t("install")),
        ("args", SdkValue::Null),
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(true)),
    ]);
    write_entity(&path, &with_field(record, "op", dead_init)).unwrap();
    let verdict = project(&home.root, "s/app");
    unfixed(&verdict, Status::Error, "project.record");
    assert_eq!(
        verdict.message.as_deref(),
        Some("an operation on s/app stopped part-way")
    );
    assert_eq!(verdict.evidence.get_text("reason"), Some("unresolved"));
    let reason = verdict.no_fix_reason.as_deref().unwrap();
    assert!(
        reason.contains("project init")
            && reason.contains("store compact")
            && reason.contains("read calls leave `op` untouched"),
        "{verdict:?}"
    );
    assert!(!reason.contains("no other call repairs"), "{verdict:?}");
}

#[test]
fn an_unresolved_delete_points_to_rerunning_delete() {
    let home = Home::new("project-unresolved-delete");
    if !native_store(&home.root, "s") {
        return;
    }
    let path = paths::project_record(&home.root, "s", "app");
    let record = read_record(&path).unwrap().unwrap();
    let dead_delete = SdkValue::map([
        ("id", t("op-delete-dead")),
        (
            "name",
            t(layerfs_store::data::project::record::intent::DELETE),
        ),
        ("phase", t("mark")),
        ("args", SdkValue::Null),
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(true)),
    ]);
    write_entity(&path, &with_field(record, "op", dead_delete)).unwrap();
    let verdict = project(&home.root, "s/app");
    unfixed(&verdict, Status::Error, "project.record");
    let reason = verdict.no_fix_reason.as_deref().unwrap();
    assert!(
        reason.contains("project delete") && reason.contains("read calls leave `op` untouched"),
        "{verdict:?}"
    );
    assert!(!reason.contains("no other call repairs"), "{verdict:?}");
}
