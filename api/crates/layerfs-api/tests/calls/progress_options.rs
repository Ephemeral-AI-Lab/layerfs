//! Check progress declarations and function-value refusal on each platform.
use layerfs_api::Kind;
use layerfs_protocol::sdk::SdkValue;

fn declaring(option: &str) -> Vec<String> {
    layerfs_api::calls()
        .into_iter()
        .filter(|call| {
            call.options
                .iter()
                .any(|o| o.name == option && o.kind == Kind::Function)
        })
        .map(|call| call.name())
        .collect()
}

#[test]
fn progress_functions_are_declared_by_their_calls() {
    #[cfg(windows)]
    assert!(declaring("on_progress").is_empty());
    #[cfg(unix)]
    // six of them doctors: each finished thing is one event
    assert_eq!(
        declaring("on_progress"),
        [
            "home.doctor",
            "project.init",
            "project.doctor",
            "project.verify",
            "project.export",
            "sandbox.create",
            "sandbox.remove",
            "sandbox.doctor",
            "workspace.exec",
            "workspace.commit",
            "workspace.doctor",
            "machine.load_image",
            "machine.start",
            "machine.stop",
            "machine.create",
            "machine.remove",
            "machine.doctor",
            "store.move",
            "store.compact",
            "store.upgrade",
            "store.doctor",
            "store.verify",
            "backup.create",
            "backup.restore"
        ]
    );
    // `workspace.exec` declares no output functions: its output is in the
    // answer only (#1274)
    assert!(declaring("stdout").is_empty());
    assert!(declaring("stderr").is_empty());
    // no other option is a function
    let functions: usize = layerfs_api::calls()
        .iter()
        .map(|call| {
            call.options
                .iter()
                .filter(|o| o.kind == Kind::Function)
                .count()
        })
        .sum();
    #[cfg(unix)]
    assert_eq!(functions, 24);
    #[cfg(windows)]
    assert_eq!(functions, 0);
}

#[cfg(unix)]
#[test]
fn function_options_are_refused_as_values_before_any_effect() {
    let create = layerfs_api::find("machine.create").expect("machine.create is in the table");
    assert!(create
        .options
        .iter()
        .any(|o| o.name == "on_progress" && o.kind == Kind::Function));
    let home =
        std::env::temp_dir().join(format!("layerfs-progress-options-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let args = SdkValue::map([
        ("name", SdkValue::text("m1")),
        ("platform", SdkValue::text("lima")),
        ("on_progress", SdkValue::text("f")),
    ]);
    let mut events = Vec::new();
    let refused = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "machine.create",
        args,
        &mut |e| events.push(e),
    )
    .expect_err("a callback cannot cross the library boundary as a value");
    assert_eq!(refused.code, "InvalidInput", "{}", refused.message);
    assert!(events.is_empty(), "refused before any effect: {events:?}");
    assert!(!home.join("machine").exists(), "nothing was created");
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(windows)]
#[test]
fn native_progress_value_is_refused_before_effects() {
    let root = std::env::temp_dir().join(format!("layerfs-native-progress-{}", std::process::id()));
    assert!(!root.try_exists().unwrap());
    let args = SdkValue::map([
        (
            "workspace",
            SdkValue::text(format!("host:{}", "11".repeat(32))),
        ),
        ("on_progress", SdkValue::text("f")),
    ]);
    let refused = layerfs_api::call(Some(&root), "workspace.status", args, &mut |_| {
        panic!("event before refusal")
    })
    .unwrap_err();
    assert_eq!(refused.code, "InvalidInput");
    assert_eq!(
        refused.message,
        "workspace.status: unknown argument `on_progress`"
    );
    assert!(!root.try_exists().unwrap());
}

#[test]
fn progress_calls_declare_phases_in_form_with_commit_and_bytes_flags() {
    let table = layerfs_api::json::parse(&layerfs_api::table_json()).unwrap();
    let SdkValue::List(calls) = table else {
        panic!("table is a list");
    };
    for entry in layerfs_api::calls() {
        let name = entry.name();
        let row = calls
            .iter()
            .find(|c| {
                c.get_text("family") == Some(entry.family) && c.get_text("call") == Some(entry.call)
            })
            .unwrap();
        let form = row.get("form").unwrap();
        if entry.progress() {
            assert!(!entry.phases.is_empty(), "{name}: missing phases");
            let SdkValue::List(phases) = form.get("phases").expect("{name}: form.phases") else {
                panic!("{name}: form.phases is not a list");
            };
            assert_eq!(phases.len(), entry.phases.len(), "{name}");
            assert!(
                entry.phases.iter().filter(|p| p.commit).count() <= 1,
                "{name}: at most one commit phase"
            );
            for (declared, json) in entry.phases.iter().zip(phases) {
                assert_eq!(json.get_text("name"), Some(declared.name), "{name}");
                assert_eq!(
                    json.get("commit"),
                    Some(&SdkValue::Bool(declared.commit)),
                    "{name}"
                );
                assert_eq!(
                    json.get("bytes"),
                    Some(&SdkValue::Bool(declared.bytes)),
                    "{name}"
                );
            }
        } else {
            assert!(entry.phases.is_empty(), "{name}: unexpected phases");
            assert!(
                form.get("phases").is_none(),
                "{name}: unexpected form.phases"
            );
        }
    }
    #[cfg(windows)]
    assert!(layerfs_api::calls().iter().all(|entry| !entry.progress()));
    #[cfg(unix)]
    check_operation_phases(&calls);
}

#[cfg(unix)]
fn check_operation_phases(calls: &[SdkValue]) {
    let find = |name: &str| {
        let (family, call) = name.split_once('.').unwrap();
        let row = calls
            .iter()
            .find(|c| c.get_text("family") == Some(family) && c.get_text("call") == Some(call))
            .unwrap();
        let SdkValue::List(phases) = row.get("form").unwrap().get("phases").unwrap() else {
            panic!("{name}");
        };
        phases
            .iter()
            .map(|p| {
                (
                    p.get_text("name").unwrap().to_owned(),
                    p.get("commit") == Some(&SdkValue::Bool(true)),
                    p.get("bytes") == Some(&SdkValue::Bool(true)),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        find("store.compact"),
        vec![
            ("mark".to_owned(), false, false),
            ("build".to_owned(), false, true),
            ("verify".to_owned(), false, false),
            ("install".to_owned(), true, false),
        ]
    );
    assert_eq!(
        find("store.upgrade"),
        vec![
            ("check".to_owned(), false, false),
            ("convert".to_owned(), false, false),
            ("verify".to_owned(), false, false),
            ("commit".to_owned(), true, false),
        ]
    );
    assert_eq!(
        find("store.move"),
        vec![
            ("check".to_owned(), false, false),
            ("snapshot".to_owned(), false, true),
            ("send".to_owned(), false, true),
            ("verify".to_owned(), false, true),
            ("install".to_owned(), false, false),
            ("record".to_owned(), true, false),
            ("retire".to_owned(), false, false),
        ]
    );
    assert_eq!(
        find("machine.start"),
        vec![
            ("bundle".to_owned(), false, false),
            ("image".to_owned(), false, false),
            ("boot".to_owned(), true, false),
            ("worker".to_owned(), false, false),
        ]
    );
    assert_eq!(
        find("machine.stop"),
        vec![
            ("check".to_owned(), false, false),
            ("stop".to_owned(), true, false),
        ]
    );
    assert_eq!(
        find("machine.create"),
        vec![
            ("bundle".to_owned(), false, false),
            ("boot".to_owned(), true, false),
            ("worker".to_owned(), false, false),
        ]
    );
    assert_eq!(
        find("machine.remove"),
        vec![
            ("check".to_owned(), false, false),
            ("delete".to_owned(), true, false),
        ]
    );
    assert_eq!(
        find("machine.load_image"),
        vec![
            ("inspect".to_owned(), false, false),
            ("lock".to_owned(), false, false),
            ("export".to_owned(), false, false),
            ("send".to_owned(), false, true),
            ("unpack".to_owned(), true, false),
        ]
    );
    assert_eq!(
        find("sandbox.create"),
        vec![
            ("inspect".to_owned(), false, false),
            ("lock".to_owned(), false, false),
            ("export".to_owned(), false, false),
            ("send".to_owned(), false, true),
            ("unpack".to_owned(), false, false),
            ("start".to_owned(), true, false),
        ]
    );
    assert_eq!(
        find("sandbox.remove"),
        vec![
            ("cancel".to_owned(), false, false),
            ("stop".to_owned(), true, false),
            ("delete".to_owned(), false, false),
        ]
    );
}
