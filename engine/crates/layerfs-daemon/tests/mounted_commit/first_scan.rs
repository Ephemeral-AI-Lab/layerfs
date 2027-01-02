//! Probe for perf/layerfs-project-549. Run only via its comparison script.
use crate::{installed, mounted::Harness, rig};
use layerfs_fuse::request::Opcode;
use layerfs_history::BranchId;
use layerfs_persistence::{PersistenceConfig, SqliteAcquisitionSchema, SqlitePersistenceProfile};
use std::{fs, path::Path, process::Command, time::Instant};

const FILES: usize = 43_324;
const FOLDERS: usize = FILES.div_ceil(8);
const SIZE: usize = 11_541;

fn populate(root: &Path) -> usize {
    for i in 0..FOLDERS {
        fs::create_dir(root.join(format!("d{i:04}"))).unwrap();
    }
    let mut bytes = vec![b'x'; SIZE];
    for i in 0..FILES {
        let tail = format!("\nMATCH549 {i:05}\n");
        bytes[SIZE - tail.len()..].copy_from_slice(tail.as_bytes());
        fs::write(root.join(format!("d{:04}/f{i:05}", i / 8)), &bytes).unwrap();
    }
    FILES + FOLDERS
}

fn grep(root: &Path) {
    let mut command = Command::new("grep");
    command
        .current_dir(root)
        .env("LC_ALL", "C")
        .args(["-r", "-F", "-n", "--", "MATCH549", "."]);
    let start = Instant::now();
    let output = command.output().unwrap();
    let elapsed = start.elapsed();
    println!("SCAN ns={}", elapsed.as_nanos());
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{:?}",
        output.stderr
    );
    assert!(elapsed.as_secs() < 25);
    let verify = Instant::now();
    let text = String::from_utf8(output.stdout).unwrap();
    let mut lines: Vec<_> = text.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines.len(), FILES);
    for (i, line) in lines.into_iter().enumerate() {
        assert_eq!(line, format!("./d{:04}/f{i:05}:2:MATCH549 {i:05}", i / 8));
    }
    println!(
        "VERIFIED files={FILES} bytes={} ns={}",
        FILES * SIZE,
        verify.elapsed().as_nanos()
    );
}

#[test]
#[ignore = "requires the isolated #549 perf fixture"]
fn scan_probe() {
    let dir = std::env::current_dir().unwrap();
    let db = dir.join("store.sqlite");
    match std::env::var("SCAN549").unwrap().as_str() {
        "prepare" => {
            let fixture = installed::Fixture::built("scan549", populate);
            fs::copy(&fixture.config.path, &db).unwrap();
            fixture.cleanup();
            fs::create_dir("native").unwrap();
            populate(Path::new("native"));
        }
        "native" => grep(Path::new("native")),
        "main" | "pr" => {
            let fixture = installed::Fixture {
                config: PersistenceConfig::sqlite(&db)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal)
                    .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables),
                branch: BranchId::from_authority([24; 16]),
                count: FILES + FOLDERS,
                directory: dir,
            };
            let store = rig::opened(&fixture);
            let h = Harness::new(store, &fixture.directory, fixture.branch);
            let ready = h.mount(1);
            let counts = || {
                h.service
                    .observed_kernel(ready.token)
                    .unwrap()
                    .unwrap()
                    .facts()
                    .opcodes
                    .opcodes
            };
            let before = counts();
            grep(rig::root(&ready));
            let end = Instant::now();
            while h.mount_work(ready.token).active != 0 {
                assert!(end.elapsed().as_secs() < 2);
                std::thread::yield_now();
            }
            let after = counts();
            let mut total = 0;
            for ((name, now), was) in Opcode::NAMES.iter().zip(after).zip(before) {
                let n = now - was;
                if n > 0 {
                    println!("OP {name} {n}");
                }
                total += n;
            }
            println!("TOTAL {total}");
            assert_eq!(h.mount_work(ready.token).terminal, 0);
            h.unmount(&ready);
            h.stop();
        }
        mode => panic!("unknown mode {mode}"),
    }
}
