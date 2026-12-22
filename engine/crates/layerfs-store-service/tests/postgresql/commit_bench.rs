//! layerfs-project#342: one full Commit and one relink Commit of a real
//! build-output tree (a cargo target folder), each timed phase by phase. A
//! measurement tool, not a gate: it asserts only that the Commits succeed.
//!
//! Set `LAYERFS_TEST_POSTGRES_URL`, `LAYERFS_BENCH_V1` and `LAYERFS_BENCH_V2`
//! (two versions of the same tree, such as a target folder before and after
//! a rebuild); NOT_RUN without them. Run with `--nocapture`, and with
//! `TMPDIR` on a real disk: the overlay holds the whole tree.
//!
//! - Commit `full`: every file and folder of V1 written into an empty
//!   Branch, as a cold build creates them.
//! - Commit `relink`: V2 applied over that Commit as cargo writes it: a file
//!   whose bytes differ is unlinked and created again (a new inode), a path
//!   only in V1 is removed, a path only in V2 is created.
//!
//! One `BENCH_DIAGNOSTIC` line names the wave caps of a handle this build
//! opens and that no row of the run is admission-eligible: nothing here
//! enforces or checks a cache state. Each Commit prints `BENCH_COMMIT`
//! (wall, stored bytes, packs, and the resident set of this process in kB
//! when the Commit began and the peak it reached, `null` off Linux), one
//! `BENCH_PHASE` line per Commit phase (wall summed over its calls, from the
//! phase marks, which every phase reaches), one `BENCH_NODE` line per timing
//! node name (wall summed over the recorded tree, which keeps at most 1,024
//! nodes, so later nodes may be missing: `BENCH_TREE` says when), the
//! Store's storage diagnostics and `BENCH_SAVE`: the Save's stage walls
//! and selection profile, with its locates by call site, packer lookups and
//! the waves each bound ended (#414, #346).
use layerfs_content::filesystem::PathName;
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId, WorkspaceId,
};
use layerfs_persistence::{PostgresCheck, PostgresHandles, PostgresSelection, SqlWork};
use layerfs_project::{init, InitRequest};
use layerfs_storage::{ReservationBlocks, Storage, StoragePolicy};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::store::{BoundWorkspace, CommitOptions, NamedBindRequest};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use layerfs_telemetry::timer::{Timing, TimingNode};
use layerfs_vfs::Operation;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"postgresql-commit-bench";
const CURSOR: [u8; 32] = [42; 32];
const PROJECT: &str = "bench";
const BRANCH: &str = "work";
/// The daemon's Store object cache.
const CACHE_BYTES: usize = 64 * 1024 * 1024;

#[test]
fn postgresql_commit_bench() {
    let (Ok(url), Ok(v1), Ok(v2)) = (
        std::env::var("LAYERFS_TEST_POSTGRES_URL"),
        std::env::var("LAYERFS_BENCH_V1"),
        std::env::var("LAYERFS_BENCH_V2"),
    ) else {
        eprintln!(
            "NOT_RUN: LAYERFS_TEST_POSTGRES_URL, LAYERFS_BENCH_V1 or LAYERFS_BENCH_V2 is unset"
        );
        return;
    };
    let (v1, v2) = (PathBuf::from(v1), PathBuf::from(v2));
    let dir = std::env::temp_dir().join(format!("lfs342-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = format!("lfs342_bench_{}", std::process::id());
    let selection = PostgresSelection::new(&url, &schema);
    let result = std::panic::catch_unwind(|| {
        initialize(&dir, &selection);
        let light = selection.clone().with_check(PostgresCheck::Light);
        let opened = open_store_observed(
            light,
            BINDING,
            CURSOR,
            OwnerConfig::default().namespaces,
            CACHE_BYTES,
            ReservationBlocks::default(),
        )
        .unwrap();
        let overlay = dir.join("overlay");
        std::fs::create_dir_all(&overlay).unwrap();
        // As a daemon assembles it: merges and Saves spill beside the
        // overlay (#414).
        opened
            .store
            .set_merge_scratch(layerfs_persistence::MergeScratch::local(overlay.clone()));
        let owner = Owner::start(
            &overlay.join("overlay.sqlite"),
            layerfs_overlay::ProfileConfig::default(),
            OwnerConfig::default(),
        )
        .unwrap();
        let service = StoreService::new(opened, &owner);
        assert!(matches!(service.store.prefill_reader(), Some(Ok(()))));
        let workspace = service
            .store
            .bind_named(
                owner.client(),
                NamedBindRequest {
                    workspace: WorkspaceId::from_authority([42; 32]).unwrap(),
                    project: PROJECT.to_owned(),
                    branch: BRANCH.to_owned(),
                },
            )
            .unwrap()
            .workspace;

        let started = Instant::now();
        let mut m = Mutation::new(&workspace).unwrap();
        let (files, bytes) = copy_tree(&mut m, &v1, "");
        m.finish().unwrap();
        println!(
            "BENCH_WRITE {{\"step\":\"full\",\"files\":{files},\"bytes\":{bytes},\"ms\":{:.0}}}",
            ms(started.elapsed())
        );
        let sql = sql_before(&service);
        commit(&workspace, "full");
        sql_print(&service, "full", sql);

        let started = Instant::now();
        let mut m = Mutation::new(&workspace).unwrap();
        let counts = relink(&mut m, &v1, &v2);
        m.finish().unwrap();
        println!(
            "BENCH_WRITE {{\"step\":\"relink\",\"modified\":{},\"removed\":{},\"added\":{},\"bytes\":{},\"ms\":{:.0}}}",
            counts.0,
            counts.1,
            counts.2,
            counts.3,
            ms(started.elapsed())
        );
        let sql = sql_before(&service);
        commit(&workspace, "relink");
        sql_print(&service, "relink", sql);

        workspace.close().unwrap();
        owner
            .client()
            .retire_namespace(workspace.route().namespace())
            .unwrap();
        drop(service);
        owner.stop().unwrap();
        cold_read(&dir, &selection, &v2);
    });
    if let Ok(mut client) = postgres::Client::connect(&url, postgres::NoTls) {
        let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    }
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// The writer's and the readers' SQL work so far.
fn sql_before(service: &StoreService) -> (SqlWork, SqlWork) {
    let (writer, readers, _) = service.opened.sql_sessions().totals();
    (writer.unwrap_or_default(), readers.unwrap_or_default())
}

fn sql_print(service: &StoreService, step: &str, (writer, readers): (SqlWork, SqlWork)) {
    let (now_writer, now_readers) = sql_before(service);
    println!(
        "BENCH_SQL {{\"step\":\"{step}\",\"writer\":{},\"readers\":{}}}",
        work_json(&now_writer.since(&writer)),
        work_json(&now_readers.since(&readers))
    );
}

fn work_json(w: &SqlWork) -> String {
    format!(
        "{{\"connects\":{},\"round_trips\":{},\"prepares\":{},\"statements\":{},\"transactions\":{},\"write_transactions\":{},\"commits\":{},\"read_snapshots\":{},\"returned_rows\":{}}}",
        w.connects,
        w.round_trips,
        w.prepares,
        w.statements,
        w.transactions,
        w.write_transactions,
        w.commits,
        w.read_snapshots,
        w.returned_rows
    )
}

/// Every path below `folder`: (Workspace path, is a folder, length).
fn listing(folder: &Path, at: &str, out: &mut Vec<(String, bool, u64)>) {
    for (name, meta) in entries(folder) {
        let path = format!("{at}/{name}");
        if meta.is_dir() {
            out.push((path.clone(), true, 0));
            listing(&folder.join(&name), &path, out);
        } else if meta.is_file() {
            out.push((path, false, meta.len()));
        }
    }
}

/// A fresh Store open (empty caches, as a new daemon or a fresh mount):
/// bind the Branch, look up every path, then read every file whole, timing
/// files below and above 1 MiB apart, with the SQL work of each step.
fn cold_read(dir: &Path, selection: &PostgresSelection, tree: &Path) {
    let opened = open_store_observed(
        selection.clone().with_check(PostgresCheck::Light),
        BINDING,
        CURSOR,
        OwnerConfig::default().namespaces,
        CACHE_BYTES,
        ReservationBlocks::default(),
    )
    .unwrap();
    let overlay = dir.join("overlay-cold");
    std::fs::create_dir_all(&overlay).unwrap();
    let owner = Owner::start(
        &overlay.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let service = StoreService::new(opened, &owner);
    assert!(matches!(service.store.prefill_reader(), Some(Ok(()))));
    let sql = sql_before(&service);
    let started = Instant::now();
    let workspace = service
        .store
        .bind_named(
            owner.client(),
            NamedBindRequest {
                workspace: WorkspaceId::from_authority([44; 32]).unwrap(),
                project: PROJECT.to_owned(),
                branch: BRANCH.to_owned(),
            },
        )
        .unwrap()
        .workspace;
    println!(
        "BENCH_COLD {{\"step\":\"bind\",\"ms\":{:.0}}}",
        ms(started.elapsed())
    );
    sql_print(&service, "cold.bind", sql);
    let mut paths = Vec::new();
    listing(tree, "", &mut paths);
    let m = Mutation::new(&workspace).unwrap();
    let sql = sql_before(&service);
    let started = Instant::now();
    let mut serials = Vec::new();
    for (path, folder, length) in &paths {
        let stat = m.resolve(path).unwrap();
        if !folder {
            serials.push((stat.serial, *length));
        }
    }
    println!(
        "BENCH_COLD {{\"step\":\"lookup\",\"paths\":{},\"ms\":{:.0}}}",
        paths.len(),
        ms(started.elapsed())
    );
    sql_print(&service, "cold.lookup", sql);
    for (label, large) in [("read_small", false), ("read_large", true)] {
        let sql = sql_before(&service);
        let started = Instant::now();
        let (mut files, mut bytes) = (0u64, 0u64);
        for (serial, length) in serials.iter().filter(|(_, l)| (*l > 1 << 20) == large) {
            let mut offset = 0u64;
            while offset < *length {
                let want = (*length - offset).min(128 << 10) as u32;
                let piece = m.read(*serial, offset, want).unwrap();
                if piece.is_empty() {
                    break;
                }
                offset += piece.len() as u64;
            }
            files += 1;
            bytes += offset;
        }
        let elapsed = started.elapsed();
        println!(
            "BENCH_COLD {{\"step\":\"{label}\",\"files\":{files},\"bytes\":{bytes},\"ms\":{:.0},\"mb_s\":{:.1}}}",
            ms(elapsed),
            bytes as f64 / 1e6 / elapsed.as_secs_f64().max(1e-9)
        );
        sql_print(&service, &format!("cold.{label}"), sql);
    }
    drop(m);
    workspace.close().unwrap();
    owner
        .client()
        .retire_namespace(workspace.route().namespace())
        .unwrap();
    drop(service);
    owner.stop().unwrap();
}

fn ms(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1e3
}

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    }
}

/// Creates the schema, Inits an empty project and forks Branch `work`.
fn initialize(dir: &Path, selection: &PostgresSelection) -> BranchId {
    let handles =
        PostgresHandles::create(selection, StoragePolicy::frozen_default(), &catalog()).unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let capacities = storage.capacities();
    println!(
        "BENCH_DIAGNOSTIC {{\"admission_eligible\":false,\"cache\":\"unchecked\",\"batch_objects\":{},\"batch_bytes\":{}}}",
        capacities.batch_objects, capacities.batch_bytes
    );
    let source = dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    let initialized = Timing::disabled("init", |timing| {
        init(
            &storage,
            &handles.history,
            InitRequest {
                source: &source,
                acquisition: &handles.acquisition,
                stack: LayerStackId::from_authority([42; 16]),
                name: HistoryName::new(PROJECT).unwrap(),
                scope_seed: [42; 32],
                deadline: Instant::now() + Duration::from_secs(60),
            },
            timing,
        )
    })
    .0
    .unwrap();
    let branch = BranchId::from_authority([43; 16]);
    handles
        .history
        .fork(&ForkRequest {
            stack: initialized.stack.id,
            branch,
            name: HistoryName::new(BRANCH).unwrap(),
            source: ForkSource::Layer(initialized.stack.head_layer),
        })
        .unwrap();
    std::fs::remove_dir_all(source).unwrap();
    branch
}

/// The sorted entries of one folder.
fn entries(folder: &Path) -> Vec<(String, std::fs::Metadata)> {
    let mut out: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, std::fs::symlink_metadata(entry.path()).unwrap())
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn mode(meta: &std::fs::Metadata) -> Option<u32> {
    Some(meta.permissions().mode() & 0o7777)
}

/// Writes `folder` into the Workspace below `at`; answers the
/// files and bytes written. Symlinks are skipped (a cargo target has none
/// that matter here).
fn copy_tree(m: &mut Mutation<'_>, folder: &Path, at: &str) -> (u64, u64) {
    let (mut files, mut bytes) = (0, 0);
    for (name, meta) in entries(folder) {
        let path = format!("{at}/{name}");
        let source = folder.join(&name);
        if meta.is_dir() {
            m.mkdir(&path, mode(&meta)).unwrap();
            let (f, b) = copy_tree(m, &source, &path);
            files += f;
            bytes += b;
        } else if meta.is_file() {
            m.write(&path, &std::fs::read(&source).unwrap(), mode(&meta))
                .unwrap();
            files += 1;
            bytes += meta.len();
        }
    }
    (files, bytes)
}

/// Removes `path` (a file, or a folder and everything below it).
fn remove(m: &mut Mutation<'_>, path: &str, folder: Option<&Path>) {
    if let Some(folder) = folder {
        for (name, meta) in entries(folder) {
            let below = format!("{path}/{name}");
            remove(
                m,
                &below,
                meta.is_dir().then(|| folder.join(&name)).as_deref(),
            );
        }
    }
    let (parent, name) = m.parent(path).unwrap();
    let name: PathName = name;
    if folder.is_some() {
        m.apply(Operation::Rmdir { parent, name }).unwrap();
    } else {
        m.apply(Operation::Unlink { parent, name }).unwrap();
    }
}

/// Applies V2 over V1 as cargo writes it; answers (modified, removed,
/// added, bytes written).
fn relink(m: &mut Mutation<'_>, v1: &Path, v2: &Path) -> (u64, u64, u64, u64) {
    let mut counts = (0, 0, 0, 0);
    walk(m, v1, v2, "", &mut counts);
    counts
}

fn walk(m: &mut Mutation<'_>, a: &Path, b: &Path, at: &str, counts: &mut (u64, u64, u64, u64)) {
    let old: BTreeMap<String, std::fs::Metadata> = entries(a).into_iter().collect();
    let new: BTreeMap<String, std::fs::Metadata> = entries(b).into_iter().collect();
    let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    for name in names {
        let path = format!("{at}/{name}");
        match (old.get(name), new.get(name)) {
            (Some(o), None) => {
                remove(m, &path, o.is_dir().then(|| a.join(name)).as_deref());
                counts.1 += 1;
            }
            (None, Some(n)) => {
                if n.is_dir() {
                    m.mkdir(&path, mode(n)).unwrap();
                    let (_, bytes) = copy_tree(m, &b.join(name), &path);
                    counts.3 += bytes;
                } else if n.is_file() {
                    m.write(&path, &std::fs::read(b.join(name)).unwrap(), mode(n))
                        .unwrap();
                    counts.3 += n.len();
                }
                counts.2 += 1;
            }
            (Some(o), Some(n)) if o.is_dir() && n.is_dir() => {
                walk(m, &a.join(name), &b.join(name), &path, counts);
            }
            (Some(o), Some(n)) if o.is_file() && n.is_file() => {
                let bytes = std::fs::read(b.join(name)).unwrap();
                if o.len() == n.len() && std::fs::read(a.join(name)).unwrap() == bytes {
                    continue;
                }
                remove(m, &path, None);
                m.write(&path, &bytes, mode(n)).unwrap();
                counts.0 += 1;
                counts.3 += n.len();
            }
            _ => {}
        }
    }
}

/// Each phase's open start, summed wall and calls.
type Phases = BTreeMap<&'static str, (Option<Instant>, Duration, u64)>;

/// One Commit, timed: its wall, each phase's summed wall and each timing
/// node name's summed wall.
fn commit(workspace: &BoundWorkspace, label: &str) {
    let phases: Rc<RefCell<Phases>> = Rc::default();
    let kept = phases.clone();
    mark_phases(Some(Box::new(move |name, end| {
        let mut phases = kept.borrow_mut();
        let entry = phases.entry(name).or_default();
        if end {
            if let Some(started) = entry.0.take() {
                entry.1 += started.elapsed();
                entry.2 += 1;
            }
        } else {
            entry.0 = Some(Instant::now());
        }
    })));
    let recording = Recording::start();
    let cpu_before = thread_cpu();
    let process_before = process_cpu();
    // Threads may end inside the Commit (its construct thread is scoped to
    // it): a sampler keeps each thread's last reading every 50 ms.
    let seen = std::sync::Arc::new(std::sync::Mutex::new(cpu_before.clone()));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let (seen, stop) = (seen.clone(), stop.clone());
        std::thread::Builder::new()
            .name("bench-sampler".to_owned())
            .spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    seen.lock().unwrap().extend(thread_cpu());
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
            .unwrap()
    };
    let (rss_reset, rss_reset_ok) = resident_reset();
    let started = Instant::now();
    let outcome = workspace.commit_captured(&CommitOptions {
        caller: None,
        force: false,
        message: Some(label.to_owned()),
        expected: None,
        writeback: false,
    });
    let wall = started.elapsed();
    let rss_hwm = if rss_reset_ok {
        status_kb("VmHWM:")
    } else {
        "null".to_owned()
    };
    let process_after = process_cpu();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sampler.join().unwrap();
    let mut cpu_after = seen.lock().unwrap().clone();
    cpu_after.extend(thread_cpu());
    mark_phases(None);
    let reports = recording.finish();
    let success = outcome.unwrap_or_else(|f| panic!("{label}: {f}"));
    println!(
        "BENCH_COMMIT {{\"step\":\"{label}\",\"ms\":{:.0},\"inserted\":{},\"reused\":{},\"packs\":{},\"stored\":{},\"metadata\":{},\"rss_reset_kb\":{rss_reset},\"rss_hwm_kb\":{rss_hwm}}}",
        ms(wall),
        success.saved.inserted,
        success.saved.reused,
        success.saved.packs,
        success.saved.stored_bytes,
        success.saved.metadata_bytes
    );
    for (name, (_, total, calls)) in phases.borrow().iter() {
        println!(
            "BENCH_PHASE {{\"step\":\"{label}\",\"phase\":\"{name}\",\"calls\":{calls},\"ms\":{:.0}}}",
            ms(*total)
        );
    }
    let mut nodes: BTreeMap<String, (Duration, u64)> = BTreeMap::new();
    let (mut count, mut incomplete) = (0, false);
    for report in &reports {
        if let Some(root) = report.root() {
            count += root.node_count();
            sum(root, &mut nodes, &mut incomplete);
        }
    }
    println!(
        "BENCH_TREE {{\"step\":\"{label}\",\"reports\":{},\"nodes\":{count},\"incomplete\":{incomplete}}}",
        reports.len()
    );
    let mut sorted: Vec<_> = nodes.into_iter().collect();
    sorted.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    for (name, (total, calls)) in sorted {
        println!(
            "BENCH_NODE {{\"step\":\"{label}\",\"node\":\"{name}\",\"calls\":{calls},\"ms\":{:.0}}}",
            ms(total)
        );
    }
    // CPU seconds each thread of this process spent in the Commit, by thread
    // name; threads that ended during it are not counted.
    let mut threads: BTreeMap<String, (f64, u64)> = BTreeMap::new();
    for (tid, (name, ticks)) in &cpu_after {
        let before = cpu_before.get(tid).map_or(0, |(_, ticks)| *ticks);
        let entry = threads.entry(name.clone()).or_default();
        entry.0 += (ticks - before) as f64 / 100.0;
        entry.1 += 1;
    }
    println!(
        "BENCH_THREAD {{\"step\":\"{label}\",\"thread\":\"(process)\",\"threads\":0,\"cpu_s\":{:.2}}}",
        (process_after - process_before) as f64 / 100.0
    );
    for (name, (seconds, count)) in &threads {
        if *seconds > 0.0 && name != "bench-sampler" {
            println!(
                "BENCH_THREAD {{\"step\":\"{label}\",\"thread\":\"{name}\",\"threads\":{count},\"cpu_s\":{seconds:.2}}}"
            );
        }
    }
    println!("BENCH_STORAGE {label} {:?}", success.storage);
    if let Some(save) = &success.save {
        println!("BENCH_SAVE {label} {save:?}");
    }
    if let Some(namespace) = &success.namespace {
        println!("BENCH_CONSTRUCTION {label} {:?}", namespace.work);
    }
}

/// One field of this process's `/proc/self/status` in kB, or `null`.
fn status_kb(field: &str) -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.strip_prefix(field)
                    .and_then(|rest| rest.split_whitespace().next().map(str::to_owned))
            })
        })
        .unwrap_or_else(|| "null".to_owned())
}

/// The resident set now (kB) and whether the peak counter restarted from it.
fn resident_reset() -> (String, bool) {
    let reset_ok = std::fs::write("/proc/self/clear_refs", "5").is_ok();
    (status_kb("VmRSS:"), reset_ok)
}

/// This process's user plus system clock ticks, ended threads included.
fn process_cpu() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let close = stat.rfind(')').unwrap();
    let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

/// Each thread of this process: its name and user plus system clock ticks
/// (`/proc/self/task/<tid>/stat` fields 14 and 15, 100 per second).
fn thread_cpu() -> BTreeMap<u64, (String, u64)> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir("/proc/self/task").unwrap() {
        let entry = entry.unwrap();
        let Ok(tid) = entry.file_name().to_string_lossy().parse::<u64>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let name = stat[open + 1..close].to_owned();
        let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
        let ticks = fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap();
        out.insert(tid, (name, ticks));
    }
    out
}

fn sum(node: &TimingNode, nodes: &mut BTreeMap<String, (Duration, u64)>, incomplete: &mut bool) {
    let entry = nodes.entry(node.name().to_owned()).or_default();
    entry.0 += node.elapsed();
    entry.1 += 1;
    *incomplete |= node.is_incomplete();
    for child in node.children() {
        sum(child, nodes, incomplete);
    }
}
