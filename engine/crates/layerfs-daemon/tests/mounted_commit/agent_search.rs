//! Interactive, isolated #549 daemon probe. See perf/layerfs-project-549/agent.py.
//! Keep process launch, output verification and memory sampling out of the daemon.
use crate::{installed, mounted::Harness};
use layerfs_daemon::bootstrap::open_store_observed;
use layerfs_fuse::request::Opcode;
use layerfs_history::{BranchId, CommitOutcome};
use layerfs_persistence::{PersistenceConfig, SqliteAcquisitionSchema, SqlitePersistenceProfile};
use layerfs_protocol::daemon::Reply;
use layerfs_storage::ReservationBlocks;
use std::io::{self, BufRead, Write};
use std::{env, fs, process::Command, time::Instant};

const CACHE: usize = 64 * 1024 * 1024;
const PAGER_KIB: u32 = 4096;

#[test]
#[ignore = "requires an isolated Linux FUSE container and #549 driver"]
fn serve() {
    let dir = env::current_dir().unwrap();
    let db = dir.join("store.sqlite");
    if env::var("AGENT549").unwrap() == "prepare" {
        let fixture = installed::Fixture::built("agent549", |source| {
            assert!(Command::new("cp")
                .args(["-a", "native/."])
                .arg(source)
                .status()
                .unwrap()
                .success());
            env::var("ENTRIES549").unwrap().parse().unwrap()
        });
        assert!(!db.exists());
        fs::copy(&fixture.config.path, db).unwrap();
        fixture.cleanup();
        return;
    }
    assert_eq!(env::var("AGENT549").unwrap(), "serve");
    let config = PersistenceConfig::sqlite(db)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let opened = open_store_observed(
        config,
        installed::BINDING,
        installed::CURSOR,
        16,
        CACHE,
        ReservationBlocks::default(),
    )
    .unwrap();
    opened.prepare_mounts().unwrap();
    let sessions = opened.sql_sessions();
    let profile = layerfs_overlay::ProfileConfig {
        pager_kib: PAGER_KIB,
        ..Default::default()
    };
    let h = Harness::with_profile(
        opened.store.clone(),
        &dir,
        BranchId::from_authority([24; 16]),
        profile,
    );
    let mut mounts = Vec::new();
    let mut tag = 0u8;
    let mut head = None;
    println!("\n@ready {CACHE} {PAGER_KIB} {}", opened.sqlite_version);
    io::stdout().flush().unwrap();
    for line in io::stdin().lock().lines() {
        match line.unwrap().as_str() {
            "mount" => {
                tag = tag.checked_add(1).unwrap();
                let ready = h.mount(tag);
                crate::mounted::fusectl::own(&ready);
                println!("@{}", ready.directory);
                mounts.push(ready);
            }
            "binding" => {
                let binding = h.status(mounts.last().unwrap().token).binding;
                assert_eq!(binding.branch.head_commit, head);
                println!("@{:?} {:?}", head, binding.effective_root);
            }
            "counts" => {
                let token = mounts.last().unwrap().token;
                let start = Instant::now();
                while h.mount_work(token).active != 0 {
                    assert!(start.elapsed().as_secs() < 2);
                    std::thread::yield_now();
                }
                let work = h.mount_work(token);
                assert_eq!(work.terminal, 0);
                let obs = h.service.observed_kernel(token).unwrap().unwrap();
                let ops = obs.facts().opcodes.opcodes;
                let cache = opened.store.cache_work().unwrap();
                assert!(cache.charged_cache_bytes <= CACHE);
                let store = opened.store.work();
                let (writer, readers, _) = sessions.totals();
                print!("@");
                for (name, count) in Opcode::NAMES.iter().zip(ops) {
                    print!(" {name}={count}");
                }
                println!(
                    " hits={} misses={} evictions={} objects={} lengths={} sql_r={} sql_w={} forget_units={} retained={} charged={}",
                    cache.cache_hits,
                    cache.cache_misses,
                    cache.evictions,
                    store.object_batches,
                    store.length_batches,
                    readers.unwrap().statements,
                    writer.unwrap().statements,
                    work.forget_units,
                    work.retained,
                    cache.charged_cache_bytes,
                );
            }
            "commit" => {
                let done = h.try_commit(mounts.last().unwrap().token).unwrap();
                let Reply::Committed {
                    outcome: CommitOutcome::Committed { record, .. },
                    merged: None,
                    folded: false,
                } = done.reply
                else {
                    panic!("expected a new Commit");
                };
                head = Some(record.id);
                println!("@{:?} {:?}", head, record.root);
            }
            "unmount" => {
                h.unmount(&mounts.pop().unwrap());
                println!("@unmounted");
            }
            "stop" => {
                assert!(mounts.is_empty());
                h.stop();
                println!("@stopped");
                return;
            }
            other => panic!("unknown probe request {other}"),
        }
        io::stdout().flush().unwrap();
    }
    panic!("unexpected end of probe input");
}
