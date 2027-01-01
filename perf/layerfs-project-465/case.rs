
// Append to tests/read_round_trips/level_chunks.rs on each measurement branch.
#[test]
#[ignore]
fn measure_walked() {
    let size: usize = std::env::var("MARKERS").unwrap().parse().unwrap();
    let files = std::env::var_os("FILES_ONLY").is_some();
    let deep = std::env::var_os("DEEP").is_some();
    let mut store = Store::sqlite("walked");
    let source = store.dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("visible"), "x").unwrap();
    let mut hidden = Vec::new();
    if deep {
        std::fs::create_dir(source.join("a")).unwrap();
        hidden.push("/a".to_owned());
        std::fs::create_dir_all(source.join("z/".repeat(128))).unwrap();
    }
    for i in 0..size {
        let name = format!("{}hidden-{i}", if deep { "z/".repeat(128) } else { String::new() });
        let entry = source.join(&name);
        if files || deep {
            std::fs::write(entry, "x").unwrap();
        } else {
            std::fs::create_dir(&entry).unwrap();
            std::fs::write(entry.join("child"), "x").unwrap();
            hidden.push(format!("/{name}/child"));
        }
        hidden.push(format!("/{name}"));
    }
    store.init(&source, &mut |_, _| {});
    let opened = store.open("hide");
    for name in &hidden {
        opened.call("project.hide_path", vec![path(name)]).unwrap();
    }
    opened.stop();

    let pause = || {
        println!("SAMPLE");
        std::io::stdin().read_line(&mut String::new()).unwrap();
    };
    let opened = store.open("cold");
    let before = opened.work();
    let args = vec![
        ("branch", SdkValue::Text("main".into())),
        ("pattern", SdkValue::Text(if deep { "/**/hidden-*".into() } else { "/**".into() })),
        path("/"),
    ];
    pause();
    let start = std::time::Instant::now();
    let result = opened.call("file.glob", args).unwrap();
    let elapsed = start.elapsed().as_nanos();
    pause();
    let work = rt::total(&rt::since(&opened.work(), &before));
    opened.stop();
    assert_eq!(result.get_int("removed_count"), Some(if deep { size as i64 } else { hidden.len() as i64 }));
    let Some(SdkValue::List(items)) = result.get("items") else {
        panic!("{result:?}");
    };
    if deep {
        assert!(items.is_empty());
    } else {
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].get_text("path"), Some("/visible"));
    }
    println!("GLOB {elapsed} {}", rt::work_json(&work));
}
