//! Regression proofs for dynamic per-Workspace SQLite overlay page-cache
//! budgeting (`layerfs_store_service::workspace::owner`).
use layerfs_os::process::{memory_info, MemoryInfo, MemoryPressure};
use layerfs_overlay::ProfileConfig;
use layerfs_store_service::workspace::owner::roster::cache_budget::{
    compute_budgets, regime_budget, MountActivity, IDLE_AFTER_CRITICAL_MS, IDLE_AFTER_NORMAL_MS,
    IDLE_AFTER_WARN_MS,
};
use layerfs_store_service::{Owner, OwnerClient, OwnerConfig, ServiceClass};
use layerfs_vfs::Route;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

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

fn query_kib(client: &OwnerClient, route: Route, class: ServiceClass) -> u32 {
    let raw = client
        .call(route, class, None, |db| db.query_cache_size())
        .unwrap();
    assert!(
        raw < 0,
        "expected negative KiB PRAGMA cache_size, got {raw}"
    );
    u32::try_from(-raw).unwrap()
}

#[test]
fn budget_math_handles_ceilings_scale_and_weighted_contention() {
    let act = |ns, last_active_ms, activity_work, in_flight| MountActivity {
        namespace: ns,
        last_active_ms,
        activity_work,
        in_flight,
    };

    let normal_16g = mem(16, 8192, MemoryPressure::Normal);
    let warn_16g = mem(16, 2500, MemoryPressure::Warn);
    let crit_16g = mem(16, 512, MemoryPressure::Critical);

    // 1 mount under Normal / Warn gets the full 64 MiB ceiling; Critical caps at 8 MiB.
    let p_norm_1 = compute_budgets(65536, Some(normal_16g), 1_000, &[act(1, 1_000, 0, false)]);
    assert_eq!(p_norm_1.regime.total_budget_kib, 512 * 1024);
    assert_eq!(p_norm_1.regime.idle_after_ms, IDLE_AFTER_NORMAL_MS);
    assert_eq!(p_norm_1.targets_kib, vec![65536]);

    let p_warn_1 = compute_budgets(65536, Some(warn_16g), 1_000, &[act(1, 1_000, 0, false)]);
    assert_eq!(p_warn_1.regime.total_budget_kib, 256 * 1024);
    assert_eq!(p_warn_1.regime.idle_after_ms, IDLE_AFTER_WARN_MS);
    assert_eq!(p_warn_1.targets_kib, vec![65536]);

    let p_crit_1 = compute_budgets(65536, Some(crit_16g), 1_000, &[act(1, 1_000, 0, false)]);
    assert_eq!(p_crit_1.regime.per_mount_cap_kib, 8192);
    assert_eq!(p_crit_1.regime.idle_kib, 256);
    assert_eq!(p_crit_1.regime.idle_after_ms, IDLE_AFTER_CRITICAL_MS);
    assert!(p_crit_1.regime.critical_release);
    assert_eq!(p_crit_1.targets_kib, vec![8192]);

    // 20 active mounts stay strictly within budget under Normal, Warn and Critical.
    let m20: Vec<_> = (1..=20).map(|i| act(i, 1_000, 0, false)).collect();
    for info in [normal_16g, warn_16g, crit_16g] {
        let p20 = compute_budgets(65536, Some(info), 1_000, &m20);
        let sum: u32 = p20.targets_kib.iter().sum();
        assert!(sum <= p20.regime.total_budget_kib);
        assert!(sum < 20 * 65536);
        assert!(p20
            .targets_kib
            .iter()
            .all(|&k| k >= 1 && k <= p20.regime.per_mount_cap_kib));
    }

    // Idle shrinkage and busy wakeup: past IDLE_AFTER_NORMAL_MS all 20 shrink to 1024 KiB.
    let p20_idle = compute_budgets(65536, Some(normal_16g), 1_000 + IDLE_AFTER_NORMAL_MS, &m20);
    assert_eq!(p20_idle.targets_kib, vec![1024; 20]);
    assert_eq!(p20_idle.next_idle_check_ms, None);

    // Waking mount 0 (or holding it in_flight) gives it 64 MiB while the other 19 stay idle.
    let mut m20_one_busy = m20.clone();
    m20_one_busy[0] = act(1, 1_000 + IDLE_AFTER_NORMAL_MS, 4, false);
    let p20_wake = compute_budgets(
        65536,
        Some(normal_16g),
        1_000 + IDLE_AFTER_NORMAL_MS,
        &m20_one_busy,
    );
    assert_eq!(p20_wake.targets_kib[0], 65536);
    assert!(p20_wake.targets_kib[1..].iter().all(|&k| k == 1024));

    let mut m20_held = m20;
    m20_held[0] = act(1, 1_000, 0, true);
    let p20_held = compute_budgets(
        65536,
        Some(normal_16g),
        1_000 + IDLE_AFTER_NORMAL_MS,
        &m20_held,
    );
    assert_eq!(p20_held.targets_kib[0], 65536);
    assert!(p20_held.targets_kib[1..].iter().all(|&k| k == 1024));

    // Weighted contention under tight 128 MiB budget: heavy mount beats light mounts.
    let tight = mem(4, 512, MemoryPressure::Normal);
    let mut weighted: Vec<_> = (1..=20).map(|i| act(i, 1_000, 0, false)).collect();
    weighted[0].activity_work = 64;
    let p_weighted = compute_budgets(65536, Some(tight), 1_000, &weighted);
    assert!(p_weighted.targets_kib[0] > p_weighted.targets_kib[1]);
    assert!(p_weighted.targets_kib.iter().sum::<u32>() <= p_weighted.regime.total_budget_kib);

    // Tiny ceiling and 256-mount scale bounds.
    let plan_tiny = compute_budgets(4, Some(normal_16g), 1_000, &[act(1, 1_000, 10, false)]);
    assert_eq!(plan_tiny.targets_kib, vec![4]);
    assert_eq!(plan_tiny.regime.idle_kib, 4);

    let m256: Vec<_> = (1..=256).map(|i| act(i, 1_000, 1, false)).collect();
    let p256 = compute_budgets(65536, Some(normal_16g), 1_000, &m256);
    assert!(p256.targets_kib.iter().sum::<u32>() <= p256.regime.total_budget_kib);

    let p256_crit = compute_budgets(65536, Some(crit_16g), 1_000, &m256);
    assert!(p256_crit.targets_kib.iter().sum::<u32>() <= p256_crit.regime.total_budget_kib);
}

#[test]
fn budget_math_below_mount_count_stays_within_budget() {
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
    let plan = compute_budgets(65536, memory, 5_000, &mounts);
    let sum: u32 = plan.targets_kib.iter().sum();
    assert_eq!(plan.targets_kib.len(), 1025);
    assert!(plan.targets_kib.iter().all(|&kib| kib >= 1));
    assert!(sum <= plan.regime.total_budget_kib);
}

#[test]
fn live_host_memory_controls_1_vs_20_mounts() {
    let dir = TempDir::new("live-host");
    let owner = start_owner(&dir, 65536, 64);
    let client = owner.client();

    let r1_before = regime_budget(65536, memory_info());
    let r1 = client.open(None, [1; 32], [1; 32]).unwrap();
    let k1 = query_kib(&client, r1, ServiceClass::General);
    let r1_after = regime_budget(65536, memory_info());

    let single_before = r1_before.per_mount_cap_kib.min(r1_before.total_budget_kib);
    let single_after = r1_after.per_mount_cap_kib.min(r1_after.total_budget_kib);
    let min_single = single_before.min(single_after);
    let max_single = single_before.max(single_after);
    assert!(
        k1 >= min_single && k1 <= max_single,
        "1 active mount cache {k1} outside live single-mount cap [{min_single}, {max_single}]"
    );
    if r1_before.pressure != MemoryPressure::Critical
        && r1_after.pressure != MemoryPressure::Critical
        && r1_before.total_budget_kib >= 65536
        && r1_after.total_budget_kib >= 65536
    {
        assert_eq!(k1, 65536, "1 active mount on live host should get 64 MiB");
    }

    let r20_open_before = regime_budget(65536, memory_info());
    let mut routes = vec![r1];
    routes.extend(open_mounts(&client, 2, 19));
    let r20_before = regime_budget(65536, memory_info());
    let per_mount: Vec<u32> = routes
        .iter()
        .map(|&r| query_kib(&client, r, ServiceClass::General))
        .collect();
    let r20_after = regime_budget(65536, memory_info());

    let max_budget = r20_open_before
        .total_budget_kib
        .max(r20_before.total_budget_kib)
        .max(r20_after.total_budget_kib);
    let sum20: u32 = per_mount.iter().sum();
    assert!(per_mount.iter().all(|&k| k >= 1));
    assert!(
        sum20 <= max_budget,
        "live host 20 mounts exceeded dynamic budget: {sum20} > {max_budget} (per_mount={per_mount:?})"
    );
    assert!(sum20 < 20 * 65536);

    owner.stop().unwrap();
}

#[test]
fn held_mount_during_concurrent_opens_stays_within_budget() {
    let dir = TempDir::new("held-concurrent");
    let owner = start_owner(&dir, 65536, 64);
    let client = owner.client();

    let r1 = client.open(None, [1; 32], [1; 32]).unwrap();
    let ws1 = client.workspace_client(r1).unwrap();
    let (ready_send, ready_recv) = sync_channel(1);
    let (read_send, read_recv) = sync_channel(1);
    let (result_send, result_recv) = sync_channel(1);

    let worker = std::thread::spawn(move || {
        ws1.call(r1, ServiceClass::General, None, move |db| {
            let before = u32::try_from(-db.query_cache_size().unwrap()).unwrap();
            ready_send.send(before).unwrap();
            read_recv.recv_timeout(Duration::from_secs(5)).unwrap();
            let after = u32::try_from(-db.query_cache_size().unwrap()).unwrap();
            result_send.send(after).unwrap();
            Ok(())
        })
        .unwrap();
    });

    let held_before = ready_recv.recv_timeout(Duration::from_secs(5)).unwrap();
    let r_open_before = regime_budget(65536, memory_info());
    let mut routes = vec![r1];
    routes.extend(open_mounts(&client, 2, 19));
    let r_query_before = regime_budget(65536, memory_info());
    let other_sum: u32 = routes[1..]
        .iter()
        .map(|&r| query_kib(&client, r, ServiceClass::General))
        .sum();
    read_send.send(()).unwrap();
    let held_after = result_recv.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.join().unwrap();
    let r_after = regime_budget(65536, memory_info());

    let max_budget = r_open_before
        .total_budget_kib
        .max(r_query_before.total_budget_kib)
        .max(r_after.total_budget_kib);
    let sum = other_sum + held_after;
    assert_eq!(
        held_after, held_before,
        "held mount should keep its cache size while locked"
    );
    assert!(
        sum <= max_budget,
        "applied PRAGMA sum {sum} > budget {max_budget} (held={held_after}, other={other_sum})"
    );
    assert!(sum < 20 * 65536);

    owner.stop().unwrap();
}

#[test]
fn idle_mounts_shrink_on_real_clock_while_busy_mount_wins_capacity() {
    let dir = TempDir::new("idle-real-clock");
    let owner = start_owner(&dir, 65536, 64);
    let client = owner.client();

    let routes = open_mounts(&client, 1, 20);
    let init_regime = regime_budget(65536, memory_info());
    // Use `ServiceClass::General` (zero activity_work delta) so mount 0 keeps
    // equal weight while all 20 mounts are active and can only grow to the
    // single-mount cap once the real clock makes mounts 1..20 idle.
    let k0_before = query_kib(&client, routes[0], ServiceClass::General);
    assert!(
        k0_before < init_regime.per_mount_cap_kib,
        "20 active mounts should constrain mount 0 below cap: {k0_before} >= {}",
        init_regime.per_mount_cap_kib
    );

    let started = Instant::now();
    let deadline = started + Duration::from_millis(IDLE_AFTER_NORMAL_MS + 4_000);
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let k0_now = query_kib(&client, routes[0], ServiceClass::General);
        let reg = regime_budget(65536, memory_info());
        let expected_cap = reg
            .per_mount_cap_kib
            .min(reg.total_budget_kib.saturating_sub(19 * reg.idle_kib));
        if k0_now >= expected_cap && k0_now > k0_before {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "background watcher did not reclaim idle mounts for busy mount in {:?}: before={k0_before} now={k0_now} expected>={expected_cap} regime={reg:?}",
            started.elapsed()
        );
    }

    owner.stop().unwrap();
}

#[test]
fn retiring_mounts_frees_budget_for_remaining_mount() {
    let dir = TempDir::new("retire-frees");
    let owner = start_owner(&dir, 65536, 64);
    let client = owner.client();

    let routes = open_mounts(&client, 1, 20);
    let init_regime = regime_budget(65536, memory_info());
    let k0_before = query_kib(&client, routes[0], ServiceClass::General);
    assert!(
        k0_before < init_regime.per_mount_cap_kib,
        "20 active mounts should constrain mount 0 below cap: {k0_before} >= {}",
        init_regime.per_mount_cap_kib
    );

    for r in &routes[1..] {
        client.retire_namespace(r.namespace()).unwrap();
    }

    let r_before = regime_budget(65536, memory_info());
    let k0_after = query_kib(&client, routes[0], ServiceClass::General);
    let r_after = regime_budget(65536, memory_info());
    let single_before = r_before.per_mount_cap_kib.min(r_before.total_budget_kib);
    let single_after = r_after.per_mount_cap_kib.min(r_after.total_budget_kib);
    let min_single = single_before.min(single_after);
    let max_single = single_before.max(single_after);

    assert!(
        k0_after > k0_before,
        "retiring 19 mounts should raise remaining mount cache: {k0_before} -> {k0_after}"
    );
    assert!(
        k0_after >= min_single && k0_after <= max_single,
        "remaining mount cache {k0_after} outside single-mount cap [{min_single}, {max_single}]"
    );

    owner.stop().unwrap();
}
