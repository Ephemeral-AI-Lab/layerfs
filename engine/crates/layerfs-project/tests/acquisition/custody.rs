//! Backing placement and cleanup custody of initial acquisition.
//!
//! A backing inside the source is refused before the source changes or an
//! operation begins. Working rows and the operation record are removed before
//! anything is published; a removal that fails is reported with its own cause
//! and what is still held; an unknown outcome leaves everything untouched.
#![cfg(unix)]
use crate::support;
use layerfs_history::records::GcScopeKind;
use layerfs_history::{HistoryCatalog, HistoryError, HistoryName, LayerStackId};
use layerfs_project::{init, InitRequest, Initialized, ProjectError, SourceRefusal};
use layerfs_storage::port::{
    acquisition::{AcquisitionError, Phase},
    PersistenceError,
};
use layerfs_telemetry::timer::Timing;
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use support::{
    memory_acquisition::MemoryAcquisition, memory_history::MemoryHistory,
    memory_metadata::MemoryMetadata, Fixture,
};

fn stack() -> LayerStackId {
    LayerStackId::from_authority([19; 16])
}

fn attempt(
    fixture: &Fixture,
    acquisition: &MemoryAcquisition,
    history: &MemoryHistory,
) -> Result<Initialized, ProjectError> {
    attempt_at(&fixture.source, acquisition, history)
}

fn attempt_at(
    source: &Path,
    acquisition: &MemoryAcquisition,
    history: &MemoryHistory,
) -> Result<Initialized, ProjectError> {
    let store = support::storage(Arc::new(MemoryMetadata::default()));
    Timing::disabled("project.init", |scope| {
        init(
            &store,
            history,
            InitRequest {
                source,
                acquisition,
                stack: stack(),
                name: HistoryName::new("main").unwrap(),
                scope_seed: [29; 32],
                deadline: Instant::now() + Duration::from_secs(60),
            },
            scope,
        )
    })
    .0
}

fn refused() -> AcquisitionError {
    AcquisitionError::Persistence(PersistenceError::Refused {
        status: "injected".into(),
    })
}

/// Names and change evidence of every entry directly inside `directory`.
fn observed(directory: &Path) -> Vec<(std::ffi::OsString, i64, i64, i64, i64)> {
    let mut seen: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let metadata = fs::symlink_metadata(entry.path()).unwrap();
            (
                entry.file_name(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        })
        .collect();
    seen.sort();
    seen
}

#[test]
fn backing_inside_source_is_refused_before_an_operation_begins() {
    let fixture = Fixture::new(0);
    let nested = fixture.source.join("nested/deeper");
    fs::create_dir_all(&nested).unwrap();
    // An outside spelling of a directory inside the source, and one that leaves
    // and re-enters the source through its parent.
    let alias = fixture.path.join("alias");
    symlink(&nested, &alias).unwrap();
    let detour = fixture.source.join("nested/../nested");
    let root_before = fs::symlink_metadata(&fixture.source).unwrap();
    let inside_before = observed(&fixture.source.join("nested"));
    let history = MemoryHistory::default();

    for placement in [&fixture.source, &nested, &alias, &detour] {
        let acquisition = MemoryAcquisition::placed_in(placement.clone());
        let error = attempt(&fixture, &acquisition, &history).unwrap_err();
        assert!(
            matches!(error, ProjectError::BackingInsideSource),
            "{placement:?}: {error:?}"
        );
        assert_eq!(acquisition.issued(), 0, "no operation is begun");
    }
    let root_after = fs::symlink_metadata(&fixture.source).unwrap();
    assert_eq!(
        (root_after.mtime(), root_after.mtime_nsec()),
        (root_before.mtime(), root_before.mtime_nsec()),
        "a refused placement must not touch the source directory"
    );
    assert_eq!(
        (root_after.ctime(), root_after.ctime_nsec()),
        (root_before.ctime(), root_before.ctime_nsec())
    );
    assert_eq!(observed(&fixture.source.join("nested")), inside_before);
    assert!(history.layer_stack(stack()).unwrap().is_none());

    // The same source is acquired once its backing is placed beside it: the
    // root, `nested` and `deeper`.
    let beside = MemoryAcquisition::placed_in(fixture.path.clone());
    let initialized = attempt(&fixture, &beside, &history).unwrap();
    assert_eq!(initialized.entries, 3);
    assert_eq!(initialized.namespace_work.entries, 3);
    assert!(beside.operations().is_empty());
}

#[test]
fn a_failed_cleanup_reports_its_cause_and_the_rows_still_held() {
    // 3011 entries and 3000 host identities: two removal jobs.
    let fixture = Fixture::new(3000);
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    acquisition.fail("discard", 2, refused());
    let outcome = attempt(&fixture, &acquisition, &history);
    let Err(ProjectError::Cleanup {
        cause,
        error,
        retained,
    }) = outcome
    else {
        panic!("expected a cleanup failure, found {outcome:?}");
    };
    assert!(cause.is_none(), "construction itself succeeded: {cause:?}");
    assert_eq!(error, refused());
    assert_eq!((retained.owner.operation, retained.owner.epoch), (1, 1));
    let work = retained
        .work
        .expect("the backing still reports its charges");
    assert_eq!(work.held_rows, 6011 - 4096);
    assert_eq!(work.removed_rows, 4096);
    // The failed job is the last unit: no repeat, no release, nothing published.
    assert_eq!(acquisition.calls("discard"), 2);
    assert_eq!(acquisition.calls("release"), 0);
    assert_eq!(acquisition.calls("advance"), 0);
    assert_eq!(
        acquisition.operations(),
        [(1, Phase::Scanning, work.held_rows)]
    );
    assert!(history.layer_stack(stack()).unwrap().is_none());
    println!("ACQUISITION_CUSTODY cleanup error={error:?} retained={retained:?}");
}

/// The portable regular-file grammar has no set-id bits; acquisition refuses
/// the entry after earlier rows are already in backing.
fn with_refused_entry() -> Fixture {
    let fixture = Fixture::new(20);
    let refused = fixture.source.join("d9/f0019");
    fs::set_permissions(&refused, fs::Permissions::from_mode(0o4644)).unwrap();
    fixture
}

#[test]
fn a_definite_failure_removes_its_rows_and_its_record() {
    let fixture = with_refused_entry();
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    let error = attempt(&fixture, &acquisition, &history).unwrap_err();
    // The refusal names its check and the entry, so a caller can act on it.
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert_eq!(*reason, SourceRefusal::Mode(0o4644));
    assert_eq!(*path, fixture.source.join("d9/f0019"));
    assert_eq!(acquisition.issued(), 1);
    assert!(
        acquisition.calls("put_entries") >= 1,
        "rows were in backing"
    );
    assert_eq!(acquisition.calls("advance"), 1);
    assert_eq!(acquisition.calls("release"), 1);
    assert!(acquisition.operations().is_empty());
    let left: Vec<_> = fs::read_dir(&fixture.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, [std::ffi::OsString::from("input")]);
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

/// A named pipe is no kind of entry LayerFS holds: the refusal names it, and
/// nothing opens it (an open would wait for a writer).
#[test]
fn a_special_file_is_refused_by_its_path() {
    let fixture = Fixture::new(20);
    let pipe = fixture.source.join("d9/pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    let error = attempt(&fixture, &acquisition, &history).unwrap_err();
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert!(reason.to_string().contains("FIFO"), "{reason}");
    assert_eq!(*path, pipe);
    assert!(acquisition.operations().is_empty());
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

#[test]
fn a_name_is_checked_for_its_length_backslashes_and_utf_8() {
    use layerfs_project::SourceRefusal;
    let check = SourceRefusal::check_name;
    assert_eq!(check(&[b'a'; 255]), Ok(()));
    assert_eq!(check("\u{6587}".repeat(85).as_bytes()), Ok(()));
    assert_eq!(check(&[b'a'; 256]), Err(SourceRefusal::NameLength(256)));
    for name in [&b"a\\b"[..], b"a\xff"] {
        assert_eq!(check(name), Err(SourceRefusal::Name));
    }
}

#[test]
fn a_name_layerfs_cannot_store_is_refused_by_its_path() {
    let fixture = Fixture::new(20);
    let odd = fixture.source.join("d9/a\\b");
    std::fs::write(&odd, "x").unwrap();
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    let error = attempt(&fixture, &acquisition, &history).unwrap_err();
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert!(reason.to_string().contains("backslash"), "{reason}");
    assert_eq!(*path, odd);
    assert!(acquisition.operations().is_empty());
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

#[test]
fn an_entry_the_host_cannot_read_is_named_and_leaves_no_rows() {
    for (name, folder) in [("d9/f0019", false), ("d9/closed", true)] {
        let fixture = Fixture::new(20);
        if fs::metadata(&fixture.source).unwrap().uid() == 0 {
            return; // root reads every file
        }
        let odd = fixture.source.join(name);
        if folder {
            fs::create_dir(&odd).unwrap();
        }
        fs::set_permissions(&odd, fs::Permissions::from_mode(0o000)).unwrap();
        let history = MemoryHistory::default();
        let acquisition = MemoryAcquisition::default();
        let error = attempt(&fixture, &acquisition, &history).unwrap_err();
        fs::set_permissions(&odd, fs::Permissions::from_mode(0o755)).unwrap();
        let ProjectError::Unreadable { path, error } = &error else {
            panic!("expected the unreadable entry, found {error:?}");
        };
        assert_eq!(*path, odd);
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(acquisition.operations().is_empty());
        assert!(history.layer_stack(stack()).unwrap().is_none());
    }
}

/// A file gone after the scan, and a hard link's names gone once its content
/// was built, are named the same way.
#[test]
fn an_entry_gone_after_the_scan_is_named_and_leaves_no_rows() {
    for unit in ["jobs", "complete_files"] {
        let fixture = Fixture::new(1);
        let names = [fixture.source.join("d0/f0000"), fixture.source.join("d0/z")];
        fs::hard_link(&names[0], &names[1]).unwrap();
        let history = MemoryHistory::default();
        let acquisition = MemoryAcquisition::default();
        let gone = names.clone();
        acquisition.before(unit, 1, move || {
            for name in gone {
                fs::remove_file(name).unwrap();
            }
        });
        let error = attempt(&fixture, &acquisition, &history).unwrap_err();
        let ProjectError::Unreadable { path, error } = &error else {
            panic!("{unit}: expected the entry that is gone, found {error:?}");
        };
        assert!(names.contains(path), "{unit}: {path:?}");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{unit}");
        assert!(acquisition.operations().is_empty(), "{unit}");
        assert!(history.layer_stack(stack()).unwrap().is_none(), "{unit}");
    }
}

#[test]
fn a_failed_cleanup_after_a_failure_keeps_both_causes() {
    let fixture = with_refused_entry();
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    acquisition.fail("discard", 1, refused());
    let outcome = attempt(&fixture, &acquisition, &history);
    let Err(ProjectError::Cleanup {
        cause,
        error,
        retained,
    }) = outcome
    else {
        panic!("expected a cleanup failure, found {outcome:?}");
    };
    assert!(
        matches!(cause.as_deref(), Some(ProjectError::InvalidInput { .. })),
        "{cause:?}"
    );
    assert_eq!(error, refused());
    let held = retained.work.expect("charges").held_rows;
    assert!(held > 0);
    // The operation recorded its own failure before its removal was refused.
    assert_eq!(acquisition.operations(), [(1, Phase::Failed, held)]);
    assert_eq!(acquisition.calls("discard"), 1);
    assert_eq!(acquisition.calls("release"), 0);
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

#[test]
fn an_unknown_outcome_leaves_the_operation_untouched() {
    let fixture = Fixture::new(40);
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    let unknown = AcquisitionError::Persistence(PersistenceError::Uncertain);
    acquisition.fail("complete_files", 1, unknown.clone());
    let outcome = attempt(&fixture, &acquisition, &history);
    let Err(ProjectError::Uncertain { cause, retained }) = outcome else {
        panic!("expected an unknown outcome, found {outcome:?}");
    };
    assert!(
        matches!(&*cause, ProjectError::Acquisition(error) if *error == unknown),
        "{cause:?}"
    );
    assert_eq!(retained.owner.operation, 1);
    assert!(retained.work.is_none(), "no further unit was attempted");
    for unit in ["discard", "release", "advance", "work"] {
        assert_eq!(acquisition.calls(unit), 0, "{unit}");
    }
    // 51 entries and 40 host identities, exactly as the failed unit left them.
    assert_eq!(acquisition.operations(), [(1, Phase::Scanning, 91)]);
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

#[test]
fn a_backing_read_failure_is_definite_and_is_cleaned_up() {
    let fixture = Fixture::new(40);
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    acquisition.fail("file_roots", 1, refused());
    let error = attempt(&fixture, &acquisition, &history).unwrap_err();
    assert!(
        matches!(&error, ProjectError::Acquisition(held) if *held == refused()),
        "{error:?}"
    );
    assert!(acquisition.operations().is_empty());
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

#[test]
fn a_symlinked_source_is_refused_by_name_before_anything_begins() {
    let fixture = Fixture::new(1);
    let link = fixture.path.join("link");
    symlink(&fixture.source, &link).unwrap();
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    let error = attempt_at(&link, &acquisition, &history).unwrap_err();
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert_eq!(*reason, SourceRefusal::NotDirectory);
    assert_eq!(*path, link);
    assert_eq!(acquisition.issued(), 0);
}

/// A git index is read with the scan, every other file after it. One that was
/// replaced in between is refused as any other file is.
#[test]
fn an_index_replaced_after_the_scan_is_refused_by_its_path() {
    let fixture = Fixture::new(1);
    let index = fixture.source.join(".git/index");
    let other = fixture.path.join("other");
    fs::create_dir(fixture.source.join(".git")).unwrap();
    for file in [&index, &other] {
        // Version 2, no entry, and git's mark for no checksum.
        let head = b"DIRC\0\0\0\x02\0\0\0\0".as_slice();
        fs::write(file, [head, &[0; 20]].concat()).unwrap();
    }
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    let replaced = index.clone();
    acquisition.before("jobs", 1, move || fs::rename(other, replaced).unwrap());
    let error = attempt(&fixture, &acquisition, &history).unwrap_err();
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert_eq!(*reason, SourceRefusal::Changed);
    assert_eq!(*path, index);
    assert!(acquisition.operations().is_empty());
}

/// The backing's `Changed` names a row of the window it was given: the
/// refusal names that row's host path and Init cleans up as for any refusal.
#[test]
fn a_changed_row_in_the_window_is_refused_by_its_path() {
    let fixture = Fixture::new(20);
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    // The first window holds the root alone, at position 0.
    acquisition.fail("put_entries", 1, AcquisitionError::Changed { position: 0 });
    let error = attempt(&fixture, &acquisition, &history).unwrap_err();
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert_eq!(*reason, SourceRefusal::Changed);
    assert_eq!(*path, fixture.source);
    assert!(acquisition.operations().is_empty());
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

/// A `Changed` position this window does not hold is not guessed at: the
/// backing's own answer is kept.
#[test]
fn a_changed_row_outside_the_window_keeps_the_backing_answer() {
    let fixture = Fixture::new(20);
    let history = MemoryHistory::default();
    let acquisition = MemoryAcquisition::default();
    let outside = AcquisitionError::Changed { position: 1 << 40 };
    acquisition.fail("put_entries", 1, outside.clone());
    let error = attempt(&fixture, &acquisition, &history).unwrap_err();
    assert!(
        matches!(&error, ProjectError::Acquisition(found) if *found == outside),
        "{error:?}"
    );
    assert!(acquisition.operations().is_empty());
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

/// #1415: an Init that published its project answers it when only the release
/// of its admission is refused; the refusal is definite, so nothing is unknown.
#[test]
fn a_refused_release_does_not_refuse_a_published_init() {
    let fixture = Fixture::new(1);
    let mut history = MemoryHistory::default();
    history.refuse_release = true;
    let acquisition = MemoryAcquisition::default();
    attempt(&fixture, &acquisition, &history).expect("the published project");
    assert!(history.layer_stack(stack()).unwrap().is_some());
}

/// F43R4-2: an Init whose admission registration or release loses its answer
/// reports `UnknownOutcomeOp` naming the project, the Init phase and the
/// durable operation, so the control's `project.add` maps it to the standard
/// `Unknown` refusal instead of flattening it to `Failed`.
#[test]
fn a_lost_init_admission_names_the_project_phase_and_operation() {
    for (register, release) in [(true, false), (false, true)] {
        let fixture = Fixture::new(1);
        let mut history = MemoryHistory::default();
        history.fail_register = register;
        history.fail_release = release;
        let acquisition = MemoryAcquisition::default();
        let error = attempt(&fixture, &acquisition, &history)
            .expect_err("a lost admission answer is a failure");
        let ProjectError::History(error) = error else {
            panic!("register={register} release={release}: {error:?}")
        };
        let HistoryError::UnknownOutcomeOp(state) = error else {
            panic!("register={register} release={release}: {error:?}")
        };
        assert_eq!(
            state.scope_kind,
            GcScopeKind::Project,
            "register={register}"
        );
        assert_eq!(state.entity, "main", "register={register}");
        assert_eq!(
            state.phase.as_deref(),
            Some("init"),
            "register={register} release={release}"
        );
        let op = state.op.as_deref().expect("the operation identity");
        assert_eq!(op.len(), 32, "register={register}: {op}");
        assert!(
            op.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "register={register}: {op}"
        );
    }
}
