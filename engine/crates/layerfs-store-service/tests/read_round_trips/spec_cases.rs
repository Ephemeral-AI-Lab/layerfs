//! #278 §3 probe: the cases of #272 spec §5.2 that were never measured, on a
//! real Store, counted as the marker-scan probe counts them (SQL work, the
//! Store's own diagnostics, elapsed time and, on Linux, the resident peak
//! above the resident size the case started at). Ignored: run by hand,
//!
//! ```text
//! cargo test --release -p layerfs-store-service --test read_round_trips spec_cases -- --ignored --nocapture --test-threads 1
//! ```
//!
//! One root holds a 16 MiB text of normal-sized chunks, a 16 MiB text of
//! 2 KiB fragments that compress little, so its records spread over many
//! packs, and 200 small files each holding a marker block. Each case runs
//! `SPEC_CASES_RUNS` (default 3) times, each on a new Store open, so no
//! locator, pack or group is cached, and prints one `SPEC_CASE` JSON line per
//! run:
//!
//! - `export` reads a whole file as an export does (`ReadBudget::STREAM`);
//! - `grep` reads it as `file grep` does (`ReadBudget::SMALL`);
//! - `scan` is the marker scan through a Commit's Save (joined metadata
//!   reads, captured), as a retried Commit runs it;
//! - `conflicted-200` scans the 200 files in one call, and its `.retry` is
//!   the same scan given the verdicts the first one returned.
//!
//! The PostgreSQL arm needs `LAYERFS_TEST_POSTGRES_URL` (NOT_RUN without it).
use super::marker_scan::{build, diagnostics_json, memory, save_named, storage, Emitted};
use crate::rt::{self, Backend, Store, BINDING, CURSOR};

use layerfs_content::file::FileView;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::merge::paths_with_markers;
use layerfs_content::object::batch::ReadBudget;
use layerfs_content::{construct_bytes, AuthenticatedObjects, ConstructionPolicy, ObjectId};
use layerfs_persistence::{Handles, SqlWork};
use layerfs_telemetry::timer::Timing;
use std::io::{self, Write};
use std::time::Instant;

/// `SPEC_CASES_MIB` (default 16): the two large files' size.
fn mib() -> usize {
    std::env::var("SPEC_CASES_MIB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(16)
}
const CONFLICTED: usize = 200;

/// Counts and drops what a read delivers.
#[derive(Default)]
struct Discard(u64);
impl Write for Discard {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A small text holding one marker block, distinct per `index`.
fn conflicted(out: &mut Emitted, index: usize) -> ObjectId {
    let text = format!(
        "file {index:03}\nkept line\n<<<<<<< ours\nour {index}\n=======\ntheir {index}\n>>>>>>> theirs\ntail\n"
    );
    let policy = ConstructionPolicy::frozen_default();
    Timing::disabled("file", |scope| {
        construct_bytes(
            policy,
            &policy.capacities(),
            text.as_bytes(),
            out,
            scope.child("file"),
        )
    })
    .0
    .unwrap()
    .root
}

struct Files {
    root: ObjectId,
    normal: ObjectId,
    scattered: ObjectId,
    conflicted: Vec<String>,
}

fn save(store: &Store) -> Files {
    let mut emitted = Emitted::default();
    let normal = build(&mut emitted, "normal", mib() << 20, false, false);
    let scattered = build(&mut emitted, "fragmented", mib() << 20, false, true);
    let mut files = vec![
        ("normal".to_owned(), normal),
        ("scattered".to_owned(), scattered),
    ];
    for index in 0..CONFLICTED {
        files.push((format!("c{index:03}"), conflicted(&mut emitted, index)));
    }
    files.sort();
    let root = save_named(store, emitted, &files);
    let conflicted = files
        .iter()
        .filter(|(name, _)| name.starts_with('c'))
        .map(|(name, _)| format!("/{name}"))
        .collect();
    Files {
        root,
        normal,
        scattered,
        conflicted,
    }
}

/// Returns the setup's freed heap to the system, so a case's resident peak
/// counts what the case itself holds, not what the 32 MiB build left free.
fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: glibc's malloc_trim takes a byte count and touches only
        // the allocator's own free memory.
        unsafe {
            malloc_trim(0);
        }
    }
}

/// Which provider a case reads through.
#[derive(Clone, Copy)]
enum Via {
    Reader,
    Save,
}

/// One cold sample: a new Store open, then `case` through `via`.
fn sample(
    store: &Store,
    name: &str,
    run: usize,
    via: Via,
    case: impl FnOnce(&dyn AuthenticatedObjects) -> u64,
) {
    let handles = Handles::open_writable(&store.selection(), BINDING, CURSOR).unwrap();
    let storage = storage(&handles);
    let save = matches!(via, Via::Save).then(|| {
        let save = storage
            .begin_save()
            .map(layerfs_storage::Save::joining_metadata_reads)
            .unwrap();
        // Marks the Save captured, as a Commit's construction does.
        let _ = save.captured_sink();
        save
    });
    let reader = matches!(via, Via::Reader).then(|| storage.reader().unwrap());
    let provider: &dyn AuthenticatedObjects = match (&save, &reader) {
        (Some(save), _) => save,
        (_, Some(reader)) => reader,
        _ => unreachable!(),
    };
    let sql_before: SqlWork = handles.diagnostics().unwrap();
    let store_before = storage.diagnostics();
    trim();
    let rss_before = memory(true);
    let started = Instant::now();
    let bytes = case(provider);
    let ms = started.elapsed().as_secs_f64() * 1e3;
    let rss_after = memory(false);
    let sql = handles.diagnostics().unwrap().since(&sql_before);
    let store_work = diagnostics_json(&storage.diagnostics(), &store_before);
    let peak = match (rss_before, rss_after) {
        (Some((_, start)), Some((peak, _))) => peak.saturating_sub(start).to_string(),
        _ => "null".to_owned(),
    };
    println!(
        "SPEC_CASE {{\"backend\":\"{}\",\"case\":\"{name}\",\"run\":{run},\"bytes\":{bytes},\"sql\":{},\"store\":{store_work},\"ms\":{ms:.1},\"peak_above_start_kib\":{peak}}}",
        store.backend.name(),
        rt::work_json(&sql),
    );
    drop(reader);
    drop(save);
    drop(storage);
    handles.close();
}

/// Reads all of `root` within `budget` into a discarding sink.
fn read_whole(reader: &dyn AuthenticatedObjects, root: ObjectId, budget: ReadBudget) -> u64 {
    let view = FileView::from_canonical(root, reader.read_canonical(root).unwrap()).unwrap();
    let mut sink = Discard::default();
    Timing::disabled("read", |scope| {
        view.read_range_within(reader, 0..view.logical_len(), &mut sink, budget, scope)
    })
    .0
    .unwrap();
    assert_eq!(sink.0, view.logical_len());
    sink.0
}

/// The marker scan of `paths` given `known`; returns the verdicts.
fn scan(
    reader: &dyn AuthenticatedObjects,
    root: ObjectId,
    paths: &[String],
    known: &[(ObjectId, bool)],
) -> Vec<(ObjectId, bool)> {
    let found = Timing::disabled("markers", |scope| {
        paths_with_markers(reader, FilesystemRootId(root), paths, known, scope)
    })
    .0
    .unwrap();
    let mut verdicts: Vec<_> = found
        .iter()
        .map(|&(_, root, marked)| (root, marked))
        .collect();
    verdicts.sort_unstable();
    verdicts
}

fn scenarios(store: &mut Store) {
    let runs: usize = std::env::var("SPEC_CASES_RUNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3);
    let source = store.dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
    store.init(&source, &mut |_, _| {});
    let files = save(store);
    let root = files.root;
    for run in 0..runs {
        for (name, file) in [("normal", files.normal), ("scattered", files.scattered)] {
            sample(
                store,
                &format!("export-{name}"),
                run,
                Via::Reader,
                |reader| read_whole(reader, file, ReadBudget::STREAM),
            );
            sample(store, &format!("grep-{name}"), run, Via::Reader, |reader| {
                read_whole(reader, file, ReadBudget::SMALL)
            });
            sample(store, &format!("scan-{name}"), run, Via::Save, |save| {
                let found = scan(save, root, &[format!("/{name}")], &[]);
                assert_eq!(found, [(file, false)]);
                (mib() << 20) as u64
            });
        }
        let mut known = Vec::new();
        sample(store, "conflicted-200", run, Via::Save, |save| {
            known = scan(save, root, &files.conflicted, &[]);
            assert_eq!(known.len(), CONFLICTED);
            assert!(known.iter().all(|verdict| verdict.1));
            0
        });
        sample(store, "conflicted-200.retry", run, Via::Save, |save| {
            assert_eq!(scan(save, root, &files.conflicted, &known), known);
            0
        });
    }
}

#[test]
#[ignore = "#278 probe: run by hand"]
fn spec_cases_sqlite() {
    let mut store = Store::sqlite("spec-cases");
    scenarios(&mut store);
}

#[test]
#[ignore = "#278 probe: run by hand"]
fn spec_cases_postgresql() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("spec_cases") else {
        return;
    };
    scenarios(&mut store);
    assert_eq!(store.backend, Backend::Postgresql);
}
