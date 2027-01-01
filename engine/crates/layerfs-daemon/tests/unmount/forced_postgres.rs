//! Live PostgreSQL publication gates use the public catalog boundary.
//! The round-trip check runs the normal fused Store without any gate.
use super::*;

// PostgreSQL schemas live only for the disposable test database. The installed
// fixture supplies mount directories and the branch identity only.
pub(super) fn pg_fixture(
    url: &str,
    label: &str,
) -> (installed::Fixture, PostgresSelection, PostgresHandles) {
    use layerfs_history::{
        ForkRequest, ForkSource, HistoryCatalogConfig, HistoryName, LayerStackId,
    };
    use layerfs_project::{init, InitRequest};
    use layerfs_storage::StoragePolicy;
    use layerfs_telemetry::timer::Timing;
    let fixture = installed::Fixture::new(0, label);
    let source = fixture.directory.join("pg_source");
    fs::create_dir(&source).unwrap();
    if label == "warm" {
        fs::write(source.join("README.md"), "seed").unwrap();
    } else {
        base_tree(&source);
    }
    let schema = format!("lfs470_{}_{label}", std::process::id());
    let selection = PostgresSelection::new(url, &schema);
    let catalog = HistoryCatalogConfig {
        binding_key: installed::BINDING.to_vec(),
        cursor_key: installed::CURSOR,
        incarnation: 1,
    };
    let handles =
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &catalog).unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let initialized = Timing::disabled("mounted.init", |timing| {
        init(
            &storage,
            &handles.history,
            InitRequest {
                source: &source,
                acquisition: &handles.acquisition,
                stack: LayerStackId::from_authority([23; 16]),
                name: HistoryName::new("installed").unwrap(),
                scope_seed: [31; 32],
                deadline: Instant::now() + Duration::from_secs(30),
            },
            timing,
        )
    })
    .0
    .unwrap();
    let branch = fixture.branch;
    handles
        .history
        .fork(&ForkRequest {
            stack: initialized.stack.id,
            branch,
            name: HistoryName::new("main").unwrap(),
            source: ForkSource::Layer(initialized.stack.head_layer),
        })
        .unwrap();
    drop(storage);

    fs::remove_dir_all(source).unwrap();
    (fixture, selection, handles)
}

#[test]
fn postgres_live_commit_detaches_during_construction_and_on_both_sides_of_publication() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    fusectl::mount();
    let (fixture, selection, handles) = pg_fixture(&url, "before_finish");
    drop(handles);
    let store = open_store(
        StoreSelection::Postgres(selection.clone()),
        installed::BINDING,
        installed::CURSOR,
        2,
        2 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let gate = Arc::new(Gate::default());
    check_detach(
        "before_finish",
        None,
        Fx::over(fixture, store),
        Hold::Constructor(gate.clone()),
        Some(gate),
        Some(&selection),
    );
    for (label, point) in [
        ("before_publication", Point::BeforePublication),
        ("before_install", Point::BeforeInstall),
    ] {
        let (fixture, selection, handles) = pg_fixture(&url, label);
        let (fx, hold) = gated_fixture(fixture, &selection, handles, point);
        check_detach(
            label,
            Some(point),
            fx,
            Hold::History(hold),
            None,
            Some(&selection),
        );
    }
}

pub(super) fn gated_fixture(
    fixture: installed::Fixture,
    selection: &PostgresSelection,
    handles: PostgresHandles,
    point: Point,
) -> (Fx, history_gate::Hold) {
    let writer = handles.storage.clone();
    let (catalog, hold) = history_gate::gated(Arc::new(handles), point, LIMIT);
    let reader = selection.clone();
    let factory: layerfs_daemon::store::ReaderFactory = Arc::new(move |_| {
        let read = PostgresHandles::open_read_only(&reader, installed::BINDING, installed::CURSOR)
            .unwrap();
        Ok(StoreReader::new(
            Storage::new(read.storage).unwrap(),
            Arc::new(read.history),
        ))
    });
    let control = factory(0).unwrap();
    let store = Store::new(
        writer,
        Arc::new(catalog),
        control,
        factory,
        2 * 1024 * 1024,
        ReservationBlocks::default(),
        16,
    )
    .unwrap();
    (Fx::over(fixture, Arc::new(store)), hold)
}

#[test]
fn postgres_daemon_death_after_detach_preserves_only_published_changes() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    check_detached_death(Some(&url));
}

#[test]
fn postgres_warm_mounted_commit_round_trips() {
    use layerfs_store_service::store::open::open_store_observed;
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    fusectl::mount();
    let (fixture, selection, handles) = pg_fixture(&url, "warm");
    drop(handles);
    let opened = open_store_observed(
        StoreSelection::Postgres(selection.with_mounts()),
        installed::BINDING,
        installed::CURSOR,
        2,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    opened.prepare_mounts().unwrap();
    let fx = Fx::over(fixture, opened.store.clone());
    let ready = fx.harness.mount(1);
    let _guard = Mounted(ready.directory.clone());
    let token = ready.token;
    let sessions = opened.sql_sessions();
    let trips = || {
        let (w, r, _) = sessions.totals();
        (w.unwrap().round_trips, r.unwrap().round_trips)
    };
    // Report overwrites separately: these read existing objects. The first
    // new file also warms the allocator. Count all sessions for the next 50.
    for i in 0..55 {
        let path = if i < 4 {
            "README.md".to_string()
        } else {
            format!("new{i}")
        };
        let write = Instant::now();
        fs::write(root(&ready).join(path), format!("iteration {i}")).unwrap();
        let write_us = write.elapsed().as_micros();
        quiet(&fx.harness, token);
        let before = trips();
        let start = Instant::now();
        let ended = commit(fx.harness.service.clone(), token, None)
            .join()
            .unwrap();
        let commit_us = start.elapsed().as_micros();
        let after = trips();
        assert!(
            matches!(ended.outcome, Ok(CommitOutcome::Committed { .. })),
            "{:?}",
            ended.outcome
        );
        let delta = (after.0 - before.0, after.1 - before.1);
        if i >= 5 {
            assert!(
                delta.0 + delta.1 <= 2,
                "warm new-file Commit {i}: {delta:?}"
            );
        }
        println!("PG mounted Commit {i} writer/readers {delta:?} write_us={write_us} commit_us={commit_us}");
    }
    fx.harness.unmount(&ready);
    drop(sessions);
    drop(opened);
    fx.finish(true);
}
