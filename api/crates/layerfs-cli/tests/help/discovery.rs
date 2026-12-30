//! Discovery works without initializing a home and reflects the API table.
use crate::common;
use common::{layerfs, run, tempdir, text};
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;

#[test]
fn version_identifies_source_and_features_without_a_home() {
    let home = tempdir("identity").join("missing");
    let plain = run(&mut layerfs(&home, &["--version"]));
    assert!(plain.status.success());
    assert_eq!(
        text(&plain.stdout),
        format!("layerfs {}\n", env!("CARGO_PKG_VERSION"))
    );
    let out = run(&mut layerfs(&home, &["--version", "--json"]));
    assert!(out.status.success(), "{}", text(&out.stderr));
    let value = json::parse(&text(&out.stdout)).unwrap();
    assert_eq!(value.get_text("version"), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(value.get_text("commit"), Some(env!("LAYERFS_BUILD_COMMIT")));
    assert_eq!(value.get_text("commit").unwrap().len(), 40);
    assert_eq!(
        value.get("dirty"),
        Some(&SdkValue::Bool(env!("LAYERFS_BUILD_DIRTY") == "true"))
    );
    let Some(SdkValue::List(features)) = value.get("features") else {
        panic!("features list");
    };
    assert!(features.contains(&SdkValue::text("postgresql")));
    assert_eq!(
        features.contains(&SdkValue::text("machine")),
        cfg!(feature = "machine")
    );
    assert_eq!(
        features.contains(&SdkValue::text("sandbox-runtime")),
        cfg!(unix) && layerfs_os::runtime::LOADER.is_some()
    );
    // the Store formats this build writes (#804 §2)
    assert_eq!(
        json::print(value.get("formats").unwrap()),
        r#"{"sqlite":5,"postgresql":8}"#
    );
    assert!(!home.exists());
    std::fs::remove_dir(home.parent().unwrap()).unwrap();
}

#[test]
fn capabilities_include_the_table_and_cli_only_commands() {
    let home = tempdir("capabilities").join("missing");
    let out = run(&mut layerfs(&home, &["help", "--json"]));
    assert!(out.status.success(), "{}", text(&out.stderr));
    let value = json::parse(&text(&out.stdout)).unwrap();
    assert_eq!(
        value.get("calls"),
        Some(&json::parse(&layerfs_api::table_json()).unwrap())
    );
    let Some(SdkValue::List(commands)) = value.get("commands") else {
        panic!("commands list");
    };
    // the doctors are table calls now: no command of their own
    assert!(commands
        .iter()
        .all(|c| !c.get_text("name").unwrap_or("").starts_with("doctor")));
    assert_eq!(
        commands
            .iter()
            .any(|c| c.get_text("name") == Some("worker")),
        cfg!(unix)
    );
    let Some(SdkValue::List(switches)) = value.get("switches") else {
        panic!("switches list");
    };
    // `--stream` is gone (#1274)
    assert!(!switches
        .iter()
        .any(|c| c.get_text("name") == Some("--stream")));
    for flag in ["--caller", "-h", "--help", "--", "--message-from"] {
        assert!(
            switches.iter().any(|s| s.get_text("name") == Some(flag)),
            "missing {flag}"
        );
    }
    // every call needs a caller, so `--caller` applies to all of them (#1638)
    let caller = switches
        .iter()
        .find(|s| s.get_text("name") == Some("--caller"))
        .unwrap();
    let Some(SdkValue::List(applies)) = caller.get("calls") else {
        panic!("--caller calls");
    };
    let every: Vec<SdkValue> = layerfs_api::calls()
        .iter()
        .map(|c| SdkValue::text(c.name()))
        .collect();
    assert_eq!(applies, &every);
    assert!(!home.exists());
    std::fs::remove_dir(home.parent().unwrap()).unwrap();
}

#[test]
fn invalid_discovery_options_are_usage_errors() {
    let home = tempdir("capabilities-usage").join("missing");
    for args in [["--version", "--bogus"], ["help", "--bogus"]] {
        let out = run(&mut layerfs(&home, &args));
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(text(&out.stderr).starts_with("layerfs: "));
    }
    assert!(!home.exists());
    std::fs::remove_dir(home.parent().unwrap()).unwrap();
}

#[cfg(unix)]
#[test]
fn explicit_force_options_are_discoverable_alongside_existing_integration_calls() {
    let home = tempdir("force-capabilities").join("missing");
    let out = run(&mut layerfs(&home, &["help", "--json"]));
    assert!(out.status.success(), "{}", text(&out.stderr));
    let value = json::parse(&text(&out.stdout)).unwrap();
    let Some(SdkValue::List(calls)) = value.get("calls") else {
        panic!("calls list");
    };
    for (family, name) in [("machine", "stop"), ("sandbox", "remove")] {
        let call = calls
            .iter()
            .find(|call| {
                call.get_text("family") == Some(family) && call.get_text("call") == Some(name)
            })
            .unwrap();
        let Some(SdkValue::List(options)) = call.get("options") else {
            panic!("call options");
        };
        let force = options
            .iter()
            .find(|option| option.get_text("name") == Some("force"))
            .unwrap();
        assert_eq!(force.get_text("kind"), Some("bool"));
        assert_eq!(force.get("optional"), Some(&SdkValue::Bool(true)));
    }
    assert!(calls
        .iter()
        .any(|call| call.get_text("family") == Some("project")
            && call.get_text("call") == Some("export")));
    assert!(!home.exists());
    std::fs::remove_dir(home.parent().unwrap()).unwrap();
}

/// `help --json` never says an option is both optional and required: one
/// that must be given is `optional: false`, `required: true` (RF re-check
/// N-G); `file edit --old-string` is one.
#[test]
fn help_json_never_calls_a_required_option_optional() {
    let home = tempdir("required-capabilities").join("missing");
    let out = run(&mut layerfs(&home, &["help", "--json"]));
    assert!(out.status.success(), "{}", text(&out.stderr));
    let value = json::parse(&text(&out.stdout)).unwrap();
    let Some(SdkValue::List(calls)) = value.get("calls") else {
        panic!("calls list");
    };
    let mut required = 0;
    for call in calls {
        for part in ["args", "options"] {
            let Some(SdkValue::List(args)) = call.get(part) else {
                continue;
            };
            for arg in args {
                if arg.get("required") == Some(&SdkValue::Bool(true)) {
                    required += 1;
                    assert_eq!(arg.get("optional"), Some(&SdkValue::Bool(false)), "{arg:?}");
                }
            }
        }
    }
    #[cfg(unix)]
    let (family, name, option) = ("file", "edit", "old_string");
    #[cfg(windows)]
    let (family, name, option) = ("workspace", "mount", "host");
    let call = calls
        .iter()
        .find(|call| call.get_text("family") == Some(family) && call.get_text("call") == Some(name))
        .unwrap();
    let Some(SdkValue::List(options)) = call.get("options") else {
        panic!("{call:?}");
    };
    let arg = options
        .iter()
        .find(|arg| arg.get_text("name") == Some(option))
        .unwrap();
    assert_eq!(arg.get("required"), Some(&SdkValue::Bool(true)));
    assert!(required > 0);
    assert!(!home.exists());
    std::fs::remove_dir(home.parent().unwrap()).unwrap();
}
