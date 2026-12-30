//! Immutable numbered namespace pages exercise real indexed/resumed reads.
use crate::support;
use layerfs_protocol::sdk::SdkValue;
use std::fs;
use support::{items, Fixture};
fn text(s: &str) -> SdkValue {
    SdkValue::text(s)
}
fn page(f: &Fixture, method: &str, number: i64, size: i64, pattern: Option<&str>) -> SdkValue {
    let mut args = vec![
        ("branch", text("main")),
        ("path", text("/")),
        ("page", SdkValue::Int(number)),
        ("pageSize", SdkValue::Int(size)),
    ];
    if let Some(pattern) = pattern {
        args.push(("pattern", text(pattern)));
    }
    f.call(method, args)
}
// The native project path accepts an empty source. The Unix host importer
// used by the populated fixtures requires metadata Windows does not expose.
#[cfg(windows)]
fn empty_namespace() -> Fixture {
    use crate::installed::{self, BINDING, CURSOR};
    use layerfs_history::{BranchId, HistoryCatalogConfig, HistoryName, LayerStackId};
    use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile, StoreSelection};
    use layerfs_project::{
        store::{AddRequest, CreateRequest, ProjectApi},
        CommandUser, InitCounters,
    };
    use layerfs_storage::StoragePolicy;
    use layerfs_telemetry::timer::Timing;
    use std::{
        path::PathBuf,
        sync::Arc,
        time::{Duration, Instant},
    };

    let root = PathBuf::from(std::env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap());
    assert!(root.is_absolute());
    let directory = root.join("namespace-empty");
    let data = directory.join("store");
    let source = directory.join("source");
    for dir in [&directory, &data, &source] {
        fs::create_dir(dir).unwrap();
    }
    let config = PersistenceConfig::sqlite(data.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let api = ProjectApi::new();
    api.create_store(CreateRequest {
        store: StoreSelection::Sqlite(config.clone()),
        policy: StoragePolicy::frozen_default(),
        catalog: HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    })
    .unwrap();
    let branch = BranchId::from_authority([24; 16]);
    let request = AddRequest {
        store: StoreSelection::Sqlite(config.clone()),
        source,
        binding: BINDING.to_vec(),
        cursor_key: CURSOR,
        stack: LayerStackId::from_authority([23; 16]),
        stack_name: HistoryName::new("installed").unwrap(),
        branch,
        branch_name: HistoryName::new("main").unwrap(),
        scope_seed: [31; 32],
        commands: CommandUser::default(),
        deadline: Instant::now() + Duration::from_secs(20),
    };
    let added = Timing::disabled("installed.empty", |timer| {
        api.add_project(request, timer, Arc::new(InitCounters::new()))
    })
    .0
    .unwrap();
    assert_eq!(added.initialized.entries, 1);
    assert_eq!(added.initialized.root, added.branch.effective_root);
    Fixture::open(installed::Fixture {
        directory,
        config,
        branch,
        count: 0,
    })
}

#[test]
#[cfg_attr(windows, ignore = "fresh private local NTFS test folder")]
fn deep_empty_directory_and_filtered_queries_prove_exhaustion_without_ordinal_caps() {
    #[cfg(not(windows))]
    let f = Fixture::new("namespace-empty", |_| 0);
    #[cfg(windows)]
    let f = empty_namespace();
    for (method, pattern) in [
        ("file.list", None),
        ("file.glob", Some("*.missing")),
        ("file.grep", Some("needle")),
    ] {
        let result = page(&f, method, 10001, 50, pattern);
        assert!(items(&result).is_empty());
        assert!(!result.get_bool("hasMore"));
    }
    f.cleanup();
}
#[test]
fn sequential_list_and_glob_pages_cross_the_replay_budget_using_indexed_boundaries() {
    let f = Fixture::new("namespace-deep-pages", |source| {
        for n in 0..10020 {
            fs::write(source.join(format!("f{n:05}")), b"").unwrap();
        }
        10020
    });
    for (method, pattern) in [("file.list", None), ("file.glob", Some("/f*"))] {
        let mut count = 0;
        for number in 1..=201 {
            let result = page(&f, method, number, 50, pattern);
            count += items(&result).len();
            assert_eq!(
                result.get_bool("hasMore"),
                number < 201,
                "{method} page {number}"
            );
        }
        assert_eq!(count, 10020);
    }
    f.cleanup();
}
#[test]
fn grep_resumes_within_a_file_and_preserves_binary_skip_counts_on_cold_and_cached_pages() {
    let f = Fixture::new("namespace-grep-resume", |source| {
        fs::write(source.join("a"), [0u8, 255]).unwrap();
        fs::write(
            source.join("b"),
            "needle one\nno\nneedle two\nneedle three\n",
        )
        .unwrap();
        fs::write(source.join("c"), [0u8, 255]).unwrap();
        fs::write(source.join("d"), "needle four\n").unwrap();
        4
    });
    let cold = page(&f, "file.grep", 2, 1, Some("needle"));
    let first = page(&f, "file.grep", 1, 1, Some("needle"));
    assert_eq!(items(&first)[0].get_int("line"), Some(1));
    let warm = page(&f, "file.grep", 2, 1, Some("needle"));
    assert_eq!(warm, cold);
    assert_eq!(items(&warm)[0].get_int("line"), Some(3));
    let third = page(&f, "file.grep", 3, 1, Some("needle"));
    assert_eq!(items(&third)[0].get_int("line"), Some(4));
    let fourth = page(&f, "file.grep", 4, 1, Some("needle"));
    assert_eq!(items(&fourth)[0].get_text("path"), Some("/d"));
    assert_eq!(fourth.get_int("skipped"), Some(2));
    let cached_end = page(&f, "file.grep", 5, 1, Some("needle"));
    let cold_end = page(&f, "file.grep", 6, 1, Some("needle"));
    assert!(items(&cached_end).is_empty());
    assert!(items(&cold_end).is_empty());
    assert_eq!(cached_end.get_int("skipped"), Some(2));
    assert_eq!(cold_end.get_int("skipped"), Some(2));
    f.cleanup();
}
#[test]
fn grep_admits_delivered_prefixes_of_large_text_and_binary_files() {
    let f = Fixture::new("namespace-grep-large-prefix", |source| {
        let mut data = vec![b'x'; 17 * 1024 * 1024];
        data[0] = 0;
        fs::write(source.join("a"), &data).unwrap();
        data[..14].copy_from_slice(b"needle\nneedle\n");
        fs::write(source.join("b"), &data).unwrap();
        2
    });
    let result = page(&f, "file.grep", 1, 1, Some("needle"));
    assert_eq!(items(&result).len(), 1);
    assert_eq!(items(&result)[0].get_text("path"), Some("/b"));
    assert!(result.get_bool("hasMore"));
    assert_eq!(result.get_int("skipped"), Some(1));
    f.cleanup();
}

#[test]
fn nested_glob_cache_keys_isolate_patterns_page_sizes_and_pinned_moving_heads() {
    let f = Fixture::new("namespace-nested-cache", |source| {
        for folder in ["allowed/src/nested", "allowed/src2", "other"] {
            fs::create_dir_all(source.join(folder)).unwrap();
        }
        for path in [
            "allowed/src/a.rs",
            "allowed/src/b.rs",
            "allowed/src/c.ts",
            "allowed/src/nested/d.rs",
            "allowed/src/nested/e.rs",
            "allowed/src/nested/f.ts",
            "allowed/src2/outside.rs",
            "other/outside.rs",
        ] {
            fs::write(source.join(path), "x\n").unwrap();
        }
        13
    });
    f.fork("work");
    let query = |pattern: &str, number, size, commit: Option<&str>| {
        let mut args = vec![
            ("branch", text("work")),
            ("path", text("/allowed")),
            ("pattern", text(pattern)),
            ("page", SdkValue::Int(number)),
            ("pageSize", SdkValue::Int(size)),
        ];
        if let Some(commit) = commit {
            args.push(("commit", text(commit)));
        }
        f.call("file.glob", args)
    };
    let primary = "/allowed/src/**/*.rs";
    let cold = query(primary, 2, 1, None);
    let at = cold.get("at").unwrap().get_text("id").unwrap().to_owned();
    let first = query(primary, 1, 1, Some(&at));
    let warm = query(primary, 2, 1, Some(&at));
    assert_eq!(warm.get("items"), cold.get("items"));
    assert_eq!(warm.get("hasMore"), cold.get("hasMore"));
    assert_eq!(warm.get("at"), cold.get("at"));
    assert!(items(&first).iter().chain(items(&warm)).all(|v| {
        matches!(v.get_text("path"), Some(p) if p.starts_with("/allowed/src/") && !p.contains("src2"))
    }));
    let grouped = query(primary, 1, 2, Some(&at));
    assert_eq!(items(&grouped).len(), 2);
    assert_eq!(items(&grouped)[0], items(&first)[0]);
    assert_eq!(items(&grouped)[1], items(&warm)[0]);
    let alternate = query("/allowed/src/nested/*.ts", 1, 1, Some(&at));
    let paths: Vec<_> = items(&alternate)
        .iter()
        .map(|v| v.get_text("path"))
        .collect();
    assert_eq!(paths, [Some("/allowed/src/nested/f.ts")]);
    let old_all = query(primary, 1, 50, Some(&at));
    f.apply(
        "work",
        vec![
            support::operation("mkdir", "/allowed/src/000"),
            support::write("/allowed/src/000/000.rs", "new\n"),
        ],
    );
    let pinned_after_move = query(primary, 2, 1, Some(&at));
    assert_eq!(pinned_after_move.get("items"), warm.get("items"));
    let pinned_cold_size = query(primary, 1, 49, Some(&at));
    assert_eq!(pinned_cold_size.get("items"), old_all.get("items"));
    let live = query(primary, 1, 50, None);
    assert_ne!(live.get("at"), old_all.get("at"));
    assert_eq!(items(&live).len(), items(&old_all).len() + 1);
    f.cleanup();
}
