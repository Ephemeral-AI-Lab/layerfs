//! layerfs-project#342: several Workspaces of one Store service (one daemon,
//! so one PostgreSQL writer session) Commit large trees at the same time.
//! Each Commit is several captured waves, so each one publishes on the
//! writer session's publication peers while the others do too. Asserts that
//! every Commit succeeds within a deadline and that every file it saved
//! reads back byte for byte.
//!
//! Set `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it. Run it alone in its
//! process (`--exact … --test-threads 1`) with `TMPDIR` on a real disk.
//! Knobs: `LAYERFS_CONCURRENT_WORKSPACES` (3), `LAYERFS_CONCURRENT_MIB` (64,
//! new incompressible bytes per Workspace and round),
//! `LAYERFS_CONCURRENT_ROUNDS` (2, or 3 with `LAYERFS_TEST_TURN=all`),
//! `LAYERFS_CONCURRENT_DEADLINE_S` (180),
//! `LAYERFS_CONCURRENT_BRANCHES` (one per Workspace): with fewer Branches
//! than Workspaces, Workspace `at` binds Branch `at % branches`, so several
//! Workspaces Commit to one Branch at once. Paths are distinct per
//! Workspace, so the Commits on one Branch merge without a conflict.
//!
//! A round past its deadline is a hang: the test prints `CONCURRENT_HANG`
//! and exits the process with status 101 at once, because the hung Commits'
//! threads and transactions would block any orderly teardown. Its schema
//! is left in place and named in that line.
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId, WorkspaceId,
};
use layerfs_persistence::{PostgresCheck, PostgresHandles, PostgresSelection};
use layerfs_project::{init, InitRequest};
use layerfs_storage::{ReservationBlocks, Storage, StoragePolicy};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::store::{BoundWorkspace, CommitOptions, NamedBindRequest};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use layerfs_telemetry::timer::Timing;
use std::path::Path;
use std::sync::{mpsc, Barrier};
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"postgresql-concurrent-commits";
const CURSOR: [u8; 32] = [42; 32];
const PROJECT: &str = "concurrent";
/// The daemon's Store object cache.
const CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Each file's length: a Commit of 64 MiB is 16 files, several waves.
const FILE_BYTES: usize = 4 << 20;

fn knob(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn postgresql_concurrent_multi_wave_commits_on_one_service() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let workspaces = knob("LAYERFS_CONCURRENT_WORKSPACES", 3).max(2) as usize;
    let mib = knob("LAYERFS_CONCURRENT_MIB", 64).max(1);
    // Keep the initial Commit and a second round reusing the same writer.
    let all = std::env::var("LAYERFS_TEST_TURN").as_deref() == Ok("all");
    let rounds = knob("LAYERFS_CONCURRENT_ROUNDS", if all { 3 } else { 2 }).max(1);
    let deadline = Duration::from_secs(knob("LAYERFS_CONCURRENT_DEADLINE_S", 180));
    let branches =
        knob("LAYERFS_CONCURRENT_BRANCHES", workspaces as u64).clamp(1, workspaces as u64) as usize;
    let files = ((mib << 20) as usize).div_ceil(FILE_BYTES);
    let dir = std::env::temp_dir().join(format!("lfs342-concurrent-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = format!("lfs342_concurrent_{}", std::process::id());
    let selection = PostgresSelection::new(&url, &schema);
    println!(
        "CONCURRENT_RUN {{\"workspaces\":{workspaces},\"branches\":{branches},\"mib\":{mib},\"files\":{files},\"rounds\":{rounds},\"deadline_s\":{},\"schema\":\"{schema}\"}}",
        deadline.as_secs()
    );
    let result = std::panic::catch_unwind(|| {
        initialize(&dir, &selection, branches);
        let opened = open_store_observed(
            selection.clone().with_check(PostgresCheck::Light),
            BINDING,
            CURSOR,
            OwnerConfig::default().namespaces,
            CACHE_BYTES,
            ReservationBlocks::default(),
        )
        .unwrap();
        let overlay = dir.join("overlay");
        std::fs::create_dir_all(&overlay).unwrap();
        let owner = Owner::start(
            &overlay.join("overlay.sqlite"),
            layerfs_overlay::ProfileConfig::default(),
            OwnerConfig::default(),
        )
        .unwrap();
        // One service: every Workspace below shares its one writer session.
        let service = StoreService::new(opened, &owner);
        assert!(matches!(service.store.prefill_reader(), Some(Ok(()))));
        let bound: Vec<BoundWorkspace> = (0..workspaces)
            .map(|at| {
                service
                    .store
                    .bind_named(
                        owner.client(),
                        NamedBindRequest {
                            workspace: WorkspaceId::from_authority([50 + at as u8; 32]).unwrap(),
                            project: PROJECT.to_owned(),
                            branch: branch_name(at % branches),
                        },
                    )
                    .unwrap()
                    .workspace
            })
            .collect();
        for round in 0..rounds {
            for (at, workspace) in bound.iter().enumerate() {
                let mut m = Mutation::new(workspace).unwrap();
                for file in 0..files {
                    let bytes = content(seed(at, round, file));
                    m.write(&path(at, round, file), &bytes, Some(0o644))
                        .unwrap();
                }
                m.finish().unwrap();
            }
            commit_all(&bound, round, deadline, &schema);
            for (at, workspace) in bound.iter().enumerate() {
                let m = Mutation::new(workspace).unwrap();
                for file in 0..files {
                    let expected = content(seed(at, round, file));
                    let stat = m.resolve(&path(at, round, file)).unwrap();
                    let got = read_whole(&m, stat.serial, expected.len());
                    assert!(
                        got == expected,
                        "round {round}, Workspace {at}, {}: read back {} bytes that differ from the {} written",
                        path(at, round, file),
                        got.len(),
                        expected.len()
                    );
                }
                m.finish().unwrap();
            }
        }
        for workspace in &bound {
            workspace.close().unwrap();
            owner
                .client()
                .retire_namespace(workspace.route().namespace())
                .unwrap();
        }
        drop(bound);
        drop(service);
        owner.stop().unwrap();
    });
    if let Ok(mut client) = postgres::Client::connect(&url, postgres::NoTls) {
        let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    }
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Starts every Workspace's Commit at once (a barrier), each on its own
/// thread, and waits for all of them until `deadline`. A Commit that fails
/// fails the test; one that does not answer in time ends the process.
fn commit_all(bound: &[BoundWorkspace], round: u64, deadline: Duration, schema: &str) {
    let barrier = Barrier::new(bound.len());
    let cpu_before = process_cpu();
    let round_started = Instant::now();
    let (done, answers) = mpsc::channel();
    let mut failures = Vec::new();
    // A BoundWorkspace borrows its service: scoped threads. A hang exits the
    // process from inside the scope, so nothing waits on its thread.
    std::thread::scope(|scope| {
        for (at, workspace) in bound.iter().enumerate() {
            let (barrier, done) = (&barrier, done.clone());
            std::thread::Builder::new()
                .name(format!("commit-{at}"))
                .spawn_scoped(scope, move || {
                    barrier.wait();
                    let started = Instant::now();
                    let outcome = workspace.commit_captured(&CommitOptions {
                        caller: None,
                        force: false,
                        message: Some(format!("round {round}, Workspace {at}")),
                        expected: None,
                        writeback: false,
                    });
                    let outcome = outcome
                        .map(|success| (success.saved.packs, success.saved.stored_bytes))
                        .map_err(|failure| failure.to_string());
                    let _ = done.send((at, started.elapsed(), outcome));
                })
                .unwrap();
        }
        drop(done);
        let started = Instant::now();
        for answered in 0..bound.len() {
            let left = deadline.saturating_sub(started.elapsed());
            match answers.recv_timeout(left) {
            Ok((at, wall, Ok((packs, stored)))) => println!(
                "CONCURRENT_COMMIT {{\"round\":{round},\"workspace\":{at},\"ms\":{},\"packs\":{packs},\"stored\":{stored}}}",
                wall.as_millis()
            ),
            Ok((at, wall, Err(failure))) => {
                println!(
                    "CONCURRENT_FAILED {{\"round\":{round},\"workspace\":{at},\"ms\":{},\"failure\":{failure:?}}}",
                    wall.as_millis()
                );
                failures.push(format!("round {round}, Workspace {at}: {failure}"));
            }
            Err(_) => {
                println!(
                    "CONCURRENT_HANG {{\"round\":{round},\"answered\":{answered},\"of\":{},\"deadline_s\":{},\"schema\":\"{schema}\"}}",
                    bound.len(),
                    deadline.as_secs()
                );
                eprintln!(
                    "round {round}: {} of {} Commits did not answer within {deadline:?}; schema {schema} left in place",
                    bound.len() - answered,
                    bound.len()
                );
                std::process::exit(101);
            }
        }
        }
    });
    // The round's wall (first spawn to last answer) and this process's CPU
    // in it: every Commit's threads, the Store service's and the owner's.
    println!(
        "CONCURRENT_ROUND {{\"round\":{round},\"commits\":{},\"wall_ms\":{},\"cpu_s\":{:.2}}}",
        bound.len(),
        round_started.elapsed().as_millis(),
        process_cpu() - cpu_before
    );
    assert!(
        failures.is_empty(),
        "concurrent Commits failed: {failures:#?}"
    );
}

/// This process's CPU seconds so far (user and system), from
/// `/proc/self/stat` at Linux's 100 ticks a second; 0 where it cannot read.
fn process_cpu() -> f64 {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return 0.0;
    };
    // Fields after the command name, which ends at the last ')': state is
    // the first, utime the 12th and stime the 13th.
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return 0.0;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let ticks = |at: usize| {
        fields
            .get(at)
            .and_then(|f| f.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (ticks(11) + ticks(12)) as f64 / 100.0
}

fn branch_name(at: usize) -> String {
    format!("work-{at}")
}

fn path(at: usize, round: u64, file: usize) -> String {
    format!("/w{at:02}-r{round}-f{file:03}.bin")
}

fn seed(at: usize, round: u64, file: usize) -> u64 {
    0x9E37_79B9_7F4A_7C15 ^ ((at as u64) << 48) ^ (round << 24) ^ file as u64
}

/// `FILE_BYTES` of incompressible bytes from `seed` (xorshift64*), so the
/// Commit stores about as many bytes as it is given.
fn content(seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut bytes = Vec::with_capacity(FILE_BYTES);
    while bytes.len() < FILE_BYTES {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        bytes.extend_from_slice(&state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    bytes
}

fn read_whole(m: &Mutation<'_>, serial: u64, length: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(length);
    loop {
        // 128 KiB: the largest read window a Mutation serves.
        let piece = m.read(serial, bytes.len() as u64, 128 << 10).unwrap();
        if piece.is_empty() {
            return bytes;
        }
        bytes.extend_from_slice(&piece);
    }
}

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    }
}

/// Creates the schema, Inits an empty project and forks `branches`
/// Branches.
fn initialize(dir: &Path, selection: &PostgresSelection, branches: usize) {
    let handles =
        PostgresHandles::create(selection, StoragePolicy::frozen_default(), &catalog()).unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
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
    for at in 0..branches {
        handles
            .history
            .fork(&ForkRequest {
                stack: initialized.stack.id,
                branch: BranchId::from_authority([60 + at as u8; 16]),
                name: HistoryName::new(&branch_name(at)).unwrap(),
                source: ForkSource::Layer(initialized.stack.head_layer),
            })
            .unwrap();
    }
    std::fs::remove_dir_all(source).unwrap();
}
