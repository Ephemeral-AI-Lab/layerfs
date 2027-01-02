//! What an import refuses, and what it leaves when it does.
//!
//! A Store inside the source is refused before anything begins. A source
//! entry that LayerFS cannot store, that cannot be read or that changed while
//! it was read is refused by its path, and nothing is published.
#![cfg(unix)]
use crate::support;
use layerfs_history::records::GcScopeKind;
use layerfs_history::{HistoryCatalog, HistoryError, HistoryName, LayerStackId};
use layerfs_project::{init, InitRequest, Initialized, ProjectError, SourceRefusal};
use layerfs_storage::Storage;
use layerfs_telemetry::timer::Timing;
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use support::{
    at_first_publication::{AtFirstPublication, PUBLISHED},
    memory_history::MemoryHistory,
    memory_metadata::MemoryMetadata,
    Fixture,
};

fn stack() -> LayerStackId {
    LayerStackId::from_authority([19; 16])
}

fn attempt(fixture: &Fixture, history: &MemoryHistory) -> Result<Initialized, ProjectError> {
    attempt_at(&fixture.source, None, history)
}

fn attempt_at(
    source: &Path,
    store_folder: Option<&Path>,
    history: &MemoryHistory,
) -> Result<Initialized, ProjectError> {
    let store = support::storage(Arc::new(MemoryMetadata::default()));
    attempt_in(&store, source, store_folder, history)
}

fn attempt_in(
    store: &Storage,
    source: &Path,
    store_folder: Option<&Path>,
    history: &MemoryHistory,
) -> Result<Initialized, ProjectError> {
    Timing::disabled("project.init", |scope| {
        init(
            store,
            history,
            InitRequest {
                source,
                store_folder,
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

/// The refusal of an import whose source `change` changes at its first
/// publication, which must leave no project.
fn refused_after(fixture: &Fixture, change: impl FnOnce() + Send + 'static) -> ProjectError {
    let history = MemoryHistory::default();
    let store = support::storage(Arc::new(AtFirstPublication::new(change)));
    let error = attempt_in(&store, &fixture.source, None, &history).unwrap_err();
    assert!(history.layer_stack(stack()).unwrap().is_none());
    error
}

/// A folder of so many links that their targets are published while it is
/// scanned: after the folders before it by name, before those behind it.
fn publishing_folder(fixture: &Fixture, name: &str) -> PathBuf {
    let folder = fixture.source.join(name);
    fs::create_dir(&folder).unwrap();
    for n in (0..PUBLISHED).rev() {
        symlink(format!("to-{n}"), folder.join(format!("s{n:05}"))).unwrap();
    }
    folder
}

fn assert_changed(error: &ProjectError, changed: &Path) {
    let ProjectError::InvalidInput { reason, path } = error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert_eq!((*reason, path.as_path()), (SourceRefusal::Changed, changed));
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
fn a_store_inside_the_source_is_refused_before_anything_begins() {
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

    for folder in [&fixture.source, &nested, &alias, &detour] {
        let error = attempt_at(&fixture.source, Some(folder), &history).unwrap_err();
        assert!(
            matches!(error, ProjectError::StoreInsideSource),
            "{folder:?}: {error:?}"
        );
    }
    let root_after = fs::symlink_metadata(&fixture.source).unwrap();
    assert_eq!(
        (root_after.mtime(), root_after.mtime_nsec()),
        (root_before.mtime(), root_before.mtime_nsec()),
        "a refused Store folder must not touch the source directory"
    );
    assert_eq!(
        (root_after.ctime(), root_after.ctime_nsec()),
        (root_before.ctime(), root_before.ctime_nsec())
    );
    assert_eq!(observed(&fixture.source.join("nested")), inside_before);
    assert!(history.layer_stack(stack()).unwrap().is_none());

    // The same source is imported into a Store beside it: the root, `nested`
    // and `deeper`.
    let initialized = attempt_at(&fixture.source, Some(&fixture.path), &history).unwrap();
    assert_eq!(initialized.entries, 3);
    assert_eq!(initialized.namespace_work.entries, 3);
}

/// The portable regular-file grammar has no set-id bits.
#[test]
fn a_refused_entry_is_named_and_leaves_nothing() {
    let fixture = Fixture::new(20);
    let refused = fixture.source.join("d9/f0019");
    fs::set_permissions(&refused, fs::Permissions::from_mode(0o4644)).unwrap();
    let history = MemoryHistory::default();
    let error = attempt(&fixture, &history).unwrap_err();
    // The refusal names its check and the entry, so a caller can act on it.
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert_eq!(*reason, SourceRefusal::Mode(0o4644));
    assert_eq!(*path, fixture.source.join("d9/f0019"));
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
    let error = attempt(&fixture, &history).unwrap_err();
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert!(reason.to_string().contains("FIFO"), "{reason}");
    assert_eq!(*path, pipe);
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
    let error = attempt(&fixture, &history).unwrap_err();
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert!(reason.to_string().contains("backslash"), "{reason}");
    assert_eq!(*path, odd);
    assert!(history.layer_stack(stack()).unwrap().is_none());
}

#[test]
fn an_entry_the_host_cannot_read_is_named() {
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
        let error = attempt(&fixture, &history).unwrap_err();
        fs::set_permissions(&odd, fs::Permissions::from_mode(0o755)).unwrap();
        let ProjectError::Unreadable { path, error } = &error else {
            panic!("expected the unreadable entry, found {error:?}");
        };
        assert_eq!(*path, odd);
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(history.layer_stack(stack()).unwrap().is_none());
    }
}

/// A file gone after the scan, and a hard link's names gone once its content
/// was built, are named the same way.
#[test]
fn an_entry_gone_after_the_scan_is_named() {
    for built in [false, true] {
        // The files publish only when the first of them was built.
        let fixture = Fixture::new(if built { PUBLISHED } else { 1 });
        let names = [fixture.source.join("d0/f0000"), fixture.source.join("d0/z")];
        fs::hard_link(&names[0], &names[1]).unwrap();
        if !built {
            publishing_folder(&fixture, "links");
        }
        let gone = names.clone();
        let error = refused_after(&fixture, move || {
            for name in gone {
                fs::remove_file(name).unwrap();
            }
        });
        let ProjectError::Unreadable { path, error } = &error else {
            panic!("built {built}: expected the entry that is gone, found {error:?}");
        };
        assert_eq!(*path, names[usize::from(built)], "built {built}");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "built {built}");
    }
}

/// A later name is not read again, but it must still name the file whose
/// content was built from the first.
#[test]
fn a_later_name_replaced_after_its_content_was_built_is_refused_by_its_path() {
    let fixture = Fixture::new(PUBLISHED);
    let later = fixture.source.join("d0/z");
    fs::hard_link(fixture.source.join("d0/f0000"), &later).unwrap();
    // Only the file is another: its content, mode and time are the same.
    let other = fixture.path.join("other");
    fs::copy(&later, &other).unwrap();
    let time = fs::metadata(&later).unwrap().modified().unwrap();
    (fs::File::options().write(true).open(&other).unwrap())
        .set_modified(time)
        .unwrap();
    let replaced = later.clone();
    let error = refused_after(&fixture, move || fs::rename(other, replaced).unwrap());
    assert_changed(&error, &later);
}

/// The later name of a file that changed after its first name was scanned.
#[test]
fn a_hard_link_that_changed_during_the_scan_is_refused_by_its_path() {
    let fixture = Fixture::new(1);
    let first = fixture.source.join("d0/f0000");
    publishing_folder(&fixture, "links");
    fs::create_dir(fixture.source.join("z")).unwrap();
    let later = fixture.source.join("z/later");
    fs::hard_link(&first, &later).unwrap();
    let error = refused_after(&fixture, move || fs::write(first, b"other").unwrap());
    assert_changed(&error, &later);
}

/// A link is looked at again when its target is read. What stands there then
/// must be the link its folder was listed with.
#[test]
fn a_link_replaced_during_the_scan_is_refused_by_its_path() {
    for link in [true, false] {
        let fixture = Fixture::new(0);
        let last = publishing_folder(&fixture, "links").join(format!("s{:05}", PUBLISHED - 1));
        let replaced = last.clone();
        let error = refused_after(&fixture, move || {
            fs::remove_file(&replaced).unwrap();
            match link {
                true => symlink("elsewhere", &replaced).unwrap(),
                false => fs::write(&replaced, b"no link").unwrap(),
            }
        });
        assert_changed(&error, &last);
    }
}

#[test]
fn a_symlinked_source_is_refused_by_name_before_anything_begins() {
    let fixture = Fixture::new(1);
    let link = fixture.path.join("link");
    symlink(&fixture.source, &link).unwrap();
    let history = MemoryHistory::default();
    let error = attempt_at(&link, None, &history).unwrap_err();
    let ProjectError::InvalidInput { reason, path } = &error else {
        panic!("expected a named source refusal, found {error:?}");
    };
    assert_eq!(*reason, SourceRefusal::NotDirectory);
    assert_eq!(*path, link);
    assert!(history.layer_stack(stack()).unwrap().is_none());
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
    publishing_folder(&fixture, "links");
    let replaced = index.clone();
    let error = refused_after(&fixture, move || fs::rename(other, replaced).unwrap());
    assert_changed(&error, &index);
}

/// #1415: an Init that published its project answers it when only the release
/// of its admission is refused; the refusal is definite, so nothing is unknown.
#[test]
fn a_refused_release_does_not_refuse_a_published_init() {
    let fixture = Fixture::new(1);
    let mut history = MemoryHistory::default();
    history.refuse_release = true;
    attempt(&fixture, &history).expect("the published project");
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
        let error = attempt(&fixture, &history).expect_err("a lost admission answer is a failure");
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
