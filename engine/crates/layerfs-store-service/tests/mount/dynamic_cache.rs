//! Regression proofs for dynamic per-Workspace SQLite overlay page-cache
//! budgeting (`layerfs_store_service::workspace::owner`).
use layerfs_os::process::{MemoryInfo, MemoryPressure};
use layerfs_overlay::ProfileConfig;
use layerfs_store_service::{Owner, OwnerClient, OwnerConfig, ServiceClass};
use layerfs_vfs::Route;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "layerfs-dyn-cache-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mem(total_gib: u64, avail_mib: u64, pressure: MemoryPressure) -> MemoryInfo {
    MemoryInfo {
        total_bytes: total_gib * 1024 * 1024 * 1024,
        available_bytes: avail_mib * 1024 * 1024,
        pressure,
    }
}

fn start_owner(dir: &TempDir, ceiling_kib: u32, namespaces: usize) -> Owner {
    Owner::start(
        &dir.0.join("overlay.sqlite"),
        ProfileConfig {
            pager_kib: ceiling_kib,
            ..ProfileConfig::default()
        },
        OwnerConfig { namespaces },
    )
    .unwrap()
}

fn open_mounts(client: &OwnerClient, first: u8, count: u8) -> Vec<Route> {
    (first..first + count)
        .map(|idx| client.open(None, [idx; 32], [idx; 32]).unwrap())
        .collect()
}

fn sum_cache_size(owner: &Owner, routes: &[Route]) -> u32 {
    routes
        .iter()
        .map(|r| (-owner.query_overlay_cache_size(r.namespace()).unwrap()) as u32)
        .sum()
}

#[test]
fn few_mounts_get_64mib_and_20_mounts_stay_strictly_bounded() {
    let dir = TempDir::new("20mounts");
    let owner = start_owner(&dir, 65536, 64);
    let client = owner.client();

    let normal_16g = mem(16, 8192, MemoryPressure::Normal);
    owner.rebalance_cache_with_memory(Some(normal_16g), 0);

    let r1 = client.open(None, [1; 32], [1; 32]).unwrap();
    owner.rebalance_cache_with_memory(Some(normal_16g), 0);
    assert_eq!(owner.query_overlay_cache_size(r1.namespace()), Some(-65536));

    // Also verify Warn on 16 GiB (~2.5 GiB avail) still keeps 1 mount at 64 MiB.
    let warn_16g = mem(16, 2500, MemoryPressure::Warn);
    let st_warn1 = owner
        .rebalance_cache_with_memory(Some(warn_16g), 0)
        .unwrap();
    assert_eq!(st_warn1.total_budget_kib, 256 * 1024);
    assert_eq!(owner.query_overlay_cache_size(r1.namespace()), Some(-65536));

    let mut routes = vec![r1];
    routes.extend(open_mounts(&client, 2, 19));

    let st_norm20 = owner
        .rebalance_cache_with_memory(Some(normal_16g), 0)
        .unwrap();
    let total_norm_kib = sum_cache_size(&owner, &routes);
    assert!(
        total_norm_kib <= st_norm20.total_budget_kib,
        "20 normal mounts exceeded budget: {total_norm_kib} > {}",
        st_norm20.total_budget_kib
    );
    assert!(total_norm_kib < 20 * 65536);

    let st_warn20 = owner
        .rebalance_cache_with_memory(Some(warn_16g), 0)
        .unwrap();
    let total_warn_kib = sum_cache_size(&owner, &routes);
    assert!(
        total_warn_kib <= st_warn20.total_budget_kib,
        "20 warn mounts exceeded budget: {total_warn_kib} > {}",
        st_warn20.total_budget_kib
    );
    assert_eq!(
        total_warn_kib,
        st_warn20.mounts.iter().map(|m| m.applied_kib).sum::<u32>()
    );

    owner.stop().unwrap();
}

#[test]
fn idle_mounts_shrink_while_busy_mount_wakes_and_wins_capacity() {
    let dir = TempDir::new("busy-idle");
    let owner = start_owner(&dir, 65536, 64);
    let client = owner.client();

    let normal_16g = mem(16, 8192, MemoryPressure::Normal);
    owner.rebalance_cache_with_memory(Some(normal_16g), 0);

    let routes = open_mounts(&client, 1, 20);

    // Advance past IDLE_AFTER_NORMAL_MS: all 20 mounts shrink to 1 MiB.
    let idle_status = owner
        .rebalance_cache_with_memory(Some(normal_16g), 5_000)
        .unwrap();
    assert_eq!(idle_status.idle_kib, 1024);
    for r in &routes {
        assert_eq!(owner.query_overlay_cache_size(r.namespace()), Some(-1024));
    }

    // Run a Mutation job on mount 0 while mounts 1..20 stay idle.
    let ws0 = client.workspace_client(routes[0]).unwrap();
    ws0.call(routes[0], ServiceClass::Mutation, None, |db| {
        assert!(db.pager_kib() > 1024);
        Ok(())
    })
    .unwrap();

    // Give the background watcher one moment to rebalance after wakeup, then also
    // assert the full busy share reaches 64 MiB while idle mounts stay at 1 MiB.
    let busy_status = owner
        .rebalance_cache_with_memory(Some(normal_16g), 0)
        .unwrap();
    assert_eq!(
        owner.query_overlay_cache_size(routes[0].namespace()),
        Some(-65536)
    );
    for r in &routes[1..] {
        assert_eq!(owner.query_overlay_cache_size(r.namespace()), Some(-1024));
    }
    assert!(busy_status.mounts[0].busy);

    // Unequal contention under a tight 128 MiB budget: heavy writer beats light readers.
    let tight = mem(4, 512, MemoryPressure::Normal);
    let mut clients = Vec::new();
    for &r in &routes {
        clients.push(client.workspace_client(r).unwrap());
    }
    for _ in 0..16 {
        clients[0]
            .call(routes[0], ServiceClass::Mutation, None, |_| Ok(()))
            .unwrap();
    }
    for i in 1..routes.len() {
        clients[i]
            .call(routes[i], ServiceClass::General, None, |_| Ok(()))
            .unwrap();
    }
    let tight_status = owner.rebalance_cache_with_memory(Some(tight), 0).unwrap();
    let k0 = (-owner
        .query_overlay_cache_size(routes[0].namespace())
        .unwrap()) as u32;
    let k1 = (-owner
        .query_overlay_cache_size(routes[1].namespace())
        .unwrap()) as u32;
    assert!(k0 > k1, "heavy mount {k0} should exceed light mount {k1}");
    let total_tight = sum_cache_size(&owner, &routes);
    assert!(total_tight <= tight_status.total_budget_kib);

    owner.stop().unwrap();
}

#[test]
fn critical_pressure_caps_active_mounts_and_watcher_auto_shrinks_idle() {
    let dir = TempDir::new("critical-auto");
    let owner = start_owner(&dir, 65536, 16);
    let client = owner.client();

    let crit_16g = mem(16, 512, MemoryPressure::Critical);
    owner.rebalance_cache_with_memory(Some(crit_16g), 0);

    let r1 = client.open(None, [1; 32], [1; 32]).unwrap();
    let r2 = client.open(None, [2; 32], [2; 32]).unwrap();

    // Active mounts under Critical pressure are capped at <= 8 MiB (8192 KiB).
    let p1 = (-owner.query_overlay_cache_size(r1.namespace()).unwrap()) as u32;
    let p2 = (-owner.query_overlay_cache_size(r2.namespace()).unwrap()) as u32;
    assert!(p1 <= 8192, "active mount 1 under critical: {p1}");
    assert!(p2 <= 8192, "active mount 2 under critical: {p2}");

    // Wait autonomously (> 250ms IDLE_AFTER_CRITICAL_MS) for the background
    // layerfs-cache-watch thread to shrink idle mounts down to 256 KiB.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let cur1 = owner.query_overlay_cache_size(r1.namespace()).unwrap();
        let cur2 = owner.query_overlay_cache_size(r2.namespace()).unwrap();
        if cur1 == -256 && cur2 == -256 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "watcher did not auto-shrink idle critical mounts in time: cur1={cur1} cur2={cur2}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    owner.stop().unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn live_host_memory_controls_1_vs_20_mounts() {
    let dir = TempDir::new("live-host");
    let owner = start_owner(&dir, 65536, 64);
    let client = owner.client();

    let r1 = client.open(None, [1; 32], [1; 32]).unwrap();
    let st1 = owner.cache_status().unwrap();
    let k1 = (-owner.query_overlay_cache_size(r1.namespace()).unwrap()) as u32;
    assert!(st1.total_budget_kib >= 4096);
    assert_eq!(k1, st1.mounts[0].applied_kib);

    let host = layerfs_os::process::memory_info().unwrap();
    if host.total_bytes >= 4 * 1024 * 1024 * 1024
        && host.available_bytes >= 1024 * 1024 * 1024
        && host.pressure != MemoryPressure::Critical
    {
        assert_eq!(k1, 65536, "1 active mount on live host should get 64 MiB");
    }

    let mut routes = vec![r1];
    routes.extend(open_mounts(&client, 2, 19));
    let st20_before = owner.cache_status().unwrap();
    let per_mount: Vec<u32> = routes
        .iter()
        .map(|r| (-owner.query_overlay_cache_size(r.namespace()).unwrap()) as u32)
        .collect();
    let st20_after = owner.cache_status().unwrap();
    let max_budget = st20_before
        .total_budget_kib
        .max(st20_after.total_budget_kib);
    let sum20: u32 = per_mount.iter().sum();
    eprintln!(
        "LIVE_HOST_CACHE total_ram_mib={} avail_mib={} pressure={:?} k1={} sum20={} budget20={}",
        host.total_bytes / (1024 * 1024),
        host.available_bytes / (1024 * 1024),
        host.pressure,
        k1,
        sum20,
        max_budget
    );
    assert!(
        sum20 <= max_budget,
        "live host 20 mounts exceeded dynamic budget: {sum20} > {} (pressure={:?}, avail={} MiB, per_mount={per_mount:?}, status={:?})",
        max_budget,
        st20_after.pressure,
        host.available_bytes / (1024 * 1024),
        st20_after.mounts
    );
    assert!(sum20 < 20 * 65536);

    owner.stop().unwrap();
}

#[test]
fn budget_math_handles_ceilings_scale_and_weighted_contention() {
    use layerfs_store_service::workspace::owner::roster::cache_budget::{
        compute_budgets, MountActivity,
    };

    let act = |ns, last_active_ms, activity_work| MountActivity {
        namespace: ns,
        last_active_ms,
        activity_work,
        in_flight: false,
    };

    let plan_tiny = compute_budgets(
        4,
        Some(mem(16, 8192, MemoryPressure::Normal)),
        1000,
        &[act(1, 1000, 10)],
    );
    assert_eq!(plan_tiny.targets_kib, vec![4]);
    assert_eq!(plan_tiny.regime.idle_kib, 4);

    let m256: Vec<_> = (1..=256).map(|i| act(i, 1000, 1)).collect();
    let p256 = compute_budgets(
        65536,
        Some(mem(16, 8192, MemoryPressure::Normal)),
        1000,
        &m256,
    );
    assert!(p256.targets_kib.iter().sum::<u32>() <= p256.regime.total_budget_kib);

    let p256_crit = compute_budgets(
        65536,
        Some(mem(16, 512, MemoryPressure::Critical)),
        1000,
        &m256,
    );
    assert!(p256_crit.targets_kib.iter().sum::<u32>() <= p256_crit.regime.total_budget_kib);
}

#[test]
fn budget_math_below_mount_count_stays_within_budget() {
    use layerfs_store_service::workspace::owner::roster::cache_budget::{
        compute_budgets, MountActivity,
    };
    let mounts: Vec<_> = (1..=1025)
        .map(|namespace| MountActivity {
            namespace,
            last_active_ms: 0,
            activity_work: 0,
            in_flight: false,
        })
        .collect();
    let memory = Some(MemoryInfo {
        total_bytes: 1024,
        available_bytes: 0,
        pressure: MemoryPressure::Normal,
    });
    let plan = compute_budgets(65536, memory, 5000, &mounts);
    let sum: u32 = plan.targets_kib.iter().sum();
    assert_eq!(plan.targets_kib.len(), 1025);
    assert!(plan.targets_kib.iter().all(|&kib| kib >= 1));
    assert!(sum <= plan.regime.total_budget_kib);
}

#[test]
fn held_mount_during_ninth_open_stays_within_budget() {
    use std::sync::mpsc::sync_channel;
    let dir = TempDir::new("held-ninth");
    let owner = start_owner(&dir, 65536, 64);
    let client = owner.client();
    let normal = mem(16, 8192, MemoryPressure::Normal);
    owner.rebalance_cache_with_memory(Some(normal), 0);
    let mut routes = open_mounts(&client, 1, 8);
    let before = owner.rebalance_cache_with_memory(Some(normal), 0).unwrap();
    assert_eq!(
        before.mounts.iter().map(|m| m.applied_kib).sum::<u32>(),
        524288
    );
    let held = routes[0];
    let ws = client.workspace_client(held).unwrap();
    let (ready_send, ready_recv) = sync_channel(1);
    let (read_send, read_recv) = sync_channel(1);
    let (result_send, result_recv) = sync_channel(1);
    let worker = std::thread::spawn(move || {
        ws.call(held, ServiceClass::General, None, move |db| {
            ready_send.send(()).unwrap();
            read_recv.recv_timeout(Duration::from_secs(5)).unwrap();
            result_send
                .send(-db.query_cache_size().unwrap() as u32)
                .unwrap();
            Ok(())
        })
        .unwrap();
    });
    ready_recv.recv_timeout(Duration::from_secs(5)).unwrap();
    routes.extend(open_mounts(&client, 9, 1));
    let status = owner.rebalance_cache_with_memory(Some(normal), 0).unwrap();
    let other = sum_cache_size(&owner, &routes[1..]);
    read_send.send(()).unwrap();
    let held_kib = result_recv.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.join().unwrap();
    let sum = other + held_kib;
    owner.stop().unwrap();
    assert!(
        sum <= status.total_budget_kib,
        "applied PRAGMA sum {sum} > budget {}",
        status.total_budget_kib
    );
}
