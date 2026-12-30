//! Removed-platform policy through the shared public call dispatcher: the
//! platforms removed in 2.0 (`firecracker`, `ssh`, `microsandbox`), whose
//! records may remain in a home.
use layerfs_api::{call, json};
use layerfs_machine::table::removed::removed_reason;
use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::Path;

const CASES: &str = include_str!("../support/disabled-platforms.json");

fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root).unwrap().display().to_string(),
                    std::fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    // the home's call log records every call, refused ones too: a line in
    // it is not a change to the home's state
    out.remove(&Path::new("trace").join("calls.jsonl").display().to_string());
    out
}

// Windows has no machine dispatcher. The retained machine and worker
// records must not expand its call table or grant local Store access.
#[cfg(windows)]
fn check_native_refusal(name: &str, platform: &str, code: &str, message: &str) {
    let expected = match name {
        "workspace.mount" => (
            "InvalidInput",
            "workspace.mount: unknown argument `sandbox`",
        ),
        "workspace.commit" => (
            "InvalidInput",
            "use the host:<id> returned by the Windows mount",
        ),
        // Both calls consult the selected Store's machine before opening it.
        "project.init" | "branch.fork" => ("Unsupported", removed_reason(platform).unwrap()),
        _ => {
            assert!(layerfs_api::find(name).is_none(), "{name}");
            assert_eq!(code, "InvalidInput", "{name}");
            assert_eq!(message, format!("no call named `{name}`"));
            return;
        }
    };
    assert_eq!((code, message), expected, "{name}");
}

#[test]
fn every_new_work_route_refuses_before_writes_or_worker_and_daemon_connections() {
    for platform in ["firecracker", "ssh", "microsandbox"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let home =
            std::env::temp_dir().join(format!("lfs-disabled-{platform}-{}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        // a home that holds records holds its `layerfs.json`, so the root
        // that names it is its own home (and keeps a call log)
        layerfs_api::home::ensure(&home).unwrap();
        let data = CASES
            .replace("$host", layerfs_api::names::HOST_MACHINE)
            .replace("$platform", platform)
            .replace("$address", &listener.local_addr().unwrap().to_string());
        let data = json::parse(&data).unwrap();
        let SdkValue::Map(files) = data.get("files").unwrap() else {
            panic!("files")
        };
        for (path, value) in files {
            let path = home.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, json::print(value)).unwrap();
        }
        let before = snapshot(&home);
        let SdkValue::List(cases) = data.get("cases").unwrap() else {
            panic!("cases")
        };
        for case in cases {
            let name = case.get_text("call").unwrap();
            #[cfg(unix)]
            let reason = removed_reason(platform).unwrap();
            let refusal = call(
                Some(crate::root::root_of(&home)),
                name,
                case.get("args").unwrap().clone(),
                &mut |_| panic!("event before refusal"),
            )
            .unwrap_err();
            #[cfg(windows)]
            check_native_refusal(name, platform, &refusal.code, &refusal.message);
            #[cfg(unix)]
            assert_eq!(
                (refusal.code.as_str(), refusal.message.as_str()),
                ("Unsupported", reason),
                "{name}"
            );
            assert_eq!(snapshot(&home), before, "{name} changed existing state");
            assert!(
                matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
                "{name} dialed a worker/daemon"
            );
        }
        // A Sandbox still carries its platform when its machine record is absent.
        std::fs::remove_file(home.join("machine/legacy/record.json")).unwrap();
        let refusal = call(
            Some(crate::root::root_of(&home)),
            "workspace.exec",
            SdkValue::map([
                ("workspace", SdkValue::text("box:one")),
                ("command", SdkValue::text("true")),
            ]),
            &mut |_| {},
        )
        .unwrap_err();
        #[cfg(windows)]
        {
            assert!(removed_reason(platform).is_some());
            check_native_refusal("workspace.exec", platform, &refusal.code, &refusal.message);
        }
        #[cfg(unix)]
        assert_eq!(refusal.message, removed_reason(platform).unwrap());
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[test]
fn disabled_selection_does_not_create_a_home() {
    let home = std::env::temp_dir().join(format!("lfs-disabled-new-{}", std::process::id()));
    assert!(!home.exists());
    for platform in ["firecracker", "ssh", "microsandbox"] {
        let args = SdkValue::map([
            ("name", SdkValue::text("new")),
            ("platform", SdkValue::text(platform)),
        ]);
        let refusal = call(
            Some(crate::root::root_of(&home)),
            "machine.create",
            args,
            &mut |_| {},
        )
        .unwrap_err();
        #[cfg(windows)]
        {
            assert!(removed_reason(platform).is_some());
            check_native_refusal("machine.create", platform, &refusal.code, &refusal.message);
        }
        #[cfg(unix)]
        assert_eq!(refusal.message, removed_reason(platform).unwrap());
        assert!(!home.exists());
    }
}
