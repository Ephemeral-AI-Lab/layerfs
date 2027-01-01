
// #1783. Each hidden path has a visible alias. Distinct contents force
// real length demands, even though each file has two names.
fn hidden_lengths(mut store: Store, n: usize, pause: impl Fn()) {
    let source = store.dir.join("source");
    std::fs::create_dir_all(source.join("hide")).unwrap();
    for i in 0..n {
        let file = source.join(format!("f{i:04}"));
        std::fs::write(&file, &i.to_le_bytes()[..3]).unwrap();
        std::fs::hard_link(&file, source.join(format!("hide/f{i:04}"))).unwrap();
    }
    store.init(&source, &mut |_, _| {});
    let opened = store.open("hide");
    opened
        .call("project.hide_path", vec![path("/hide")])
        .unwrap();
    opened.stop();

    let opened = store.open("cold");
    let before = opened.work();
    pause();
    let start = std::time::Instant::now();
    let stats = opened.call("project.stats", vec![path("/")]).unwrap();
    let elapsed = start.elapsed().as_nanos();
    pause();
    let work = rt::total(&rt::since(&opened.work(), &before));
    opened.stop();
    assert_eq!(stats.get("complete"), Some(&SdkValue::Bool(true)));
    assert_eq!(stats.get_int("files"), Some(n as i64));
    assert_eq!(stats.get_int("logical"), Some(3 * n as i64));
    println!("HIDDEN_LENGTHS {elapsed} {}", rt::work_json(&work));
}

/// Driven by perf/layerfs-1783/stats.py. The two pauses let the parent
/// sample resources around the call alone, excluding Init and cleanup.
#[test]
#[ignore]
fn measure_hidden_lengths() {
    let n = std::env::var("STATS_LINKS").unwrap().parse().unwrap();
    let store = if std::env::var_os("LAYERFS_TEST_POSTGRES_URL").is_some() {
        Store::postgresql("links").unwrap()
    } else {
        Store::sqlite("links")
    };
    hidden_lengths(store, n, || {
        println!("SAMPLE");
        std::io::stdin().read_line(&mut String::new()).unwrap();
    });
}
