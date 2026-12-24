//! Reading a large file gives memory back once it pauses (layerfs-project#413):
//! the daemon's one Service constructor has the Store report a pause of its
//! read-aheads where Commits and unmounts are noted, so the heap is trimmed.
//! No mount and no allocator: the trim is a counter, the read goes through a
//! Workspace's own reader.
use crate::installed;
use layerfs_content::filesystem::PathName;
use layerfs_daemon::application::internals::serving_service;
use layerfs_history::{HistoryCatalog, WorkspaceId};
use layerfs_os::process::{trim_after_quiet, Quiet};
use layerfs_persistence::SqliteHandles;
use layerfs_store_service::store::{checked_base, open::open_store_observed};
use layerfs_store_service::{Owner, OwnerConfig};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

const FILE: usize = 16 * 1024 * 1024;
const READ: u32 = 128 * 1024;

fn noise() -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..FILE)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn a_pause_after_a_large_read_has_the_heap_trimmed_once() {
    let bytes = noise();
    let fixture = installed::Fixture::built("read-pause", |source| {
        std::fs::write(source.join("large"), &bytes).unwrap();
        1
    });
    let snapshot = SqliteHandles::open_read_only(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
    )
    .unwrap()
    .history
    .branch_snapshot(fixture.branch)
    .unwrap()
    .unwrap();
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        2,
        64 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let overlay = fixture.directory.join("overlay");
    std::fs::create_dir(&overlay).unwrap();
    let owner = Owner::start(
        &overlay.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let quiet = Arc::new(Quiet::default());
    let service = serving_service(
        opened.store.clone(),
        &owner,
        None,
        None,
        0,
        overlay.join("overlay.sqlite").to_str().unwrap(),
        &quiet,
    );
    let trims = Arc::new(AtomicUsize::new(0));
    let (watched, counted) = (quiet, trims.clone());
    std::thread::spawn(move || {
        let still = Duration::from_millis(100);
        trim_after_quiet(&watched, still, Duration::from_secs(60), || {
            counted.fetch_add(1, Ordering::SeqCst);
            true
        })
    });
    let workspace = WorkspaceId::from_authority([1; 32]).unwrap();
    opened.store.mount_reader(workspace).unwrap();
    let ports = opened.store.ports_for(snapshot.scope, workspace);
    let base = checked_base(ports.client(), &snapshot).unwrap();
    let name = PathName::new("large").unwrap();
    let serial = base
        .child(base.root().root_inode().serial(), &name)
        .unwrap()
        .serial;
    for offset in (0..FILE).step_by(READ as usize) {
        let mut out = Vec::new();
        let read = base.plan_read(serial, offset as u64, READ).unwrap();
        read.emit(&mut out).unwrap();
        assert_eq!(out, bytes[offset..offset + READ as usize], "at {offset}");
    }
    assert!(opened.store.cache_work().unwrap().background_read_aheads > 0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while trims.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "the pause was not noted");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(trims.load(Ordering::SeqCst), 1);
    drop((base, ports));
    opened.store.close_reader(workspace).unwrap();
    opened.store.stop_reads();
    drop((service, opened));
    owner.stop().unwrap();
    fixture.cleanup();
}
