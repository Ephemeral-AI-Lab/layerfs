//! A record that cannot be read (conformance R4 F5): the home's doctor
//! still answers every other node, the bad records are its `home.record`
//! error, and a machine only a Sandbox names is not there. Reaches the walk
//! (S1 piece C): built `--no-run` until integration.
use crate::nodes::{list, node, status, t};
use layerfs_api::home::{paths, write_entity};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-dur-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn call(home: &Path, name: &str, pairs: Vec<(&str, SdkValue)>) -> Result<SdkValue, SdkRefusal> {
    let args = pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        SdkValue::Map(args),
        &mut |_| {},
    )
}

fn answer(home: &Path, name: &str, pairs: Vec<(&str, SdkValue)>) -> SdkValue {
    call(home, name, pairs).unwrap_or_else(|r| panic!("{name}: {} {}", r.code, r.message))
}

fn garbage(path: PathBuf) {
    layerfs_home::disk::private_dir(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{ not a record").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn an_unreadable_record_is_the_home_s_record_error_and_its_siblings_are_checked() {
    let _env = crate::env_lock();
    // a stand-in `docker` that is not running: the built-in docker machine
    // answers at once
    let tools = tempdir("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let docker = tools.join("docker");
    std::fs::write(&docker, "#!/bin/sh\necho 'Cannot connect' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![tools];
    dirs.extend(std::env::split_paths(&path));
    std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());
    std::env::set_var("LAYERFS_TOOL_FALLBACKS", "");

    let home = tempdir("home");
    crate::root::made(&home);
    answer(&home, "home.init", Vec::new());
    write_entity(
        &paths::store_record(&home, "cache"),
        &SdkValue::map([
            ("name", t("cache")),
            ("kind", t("sqlite")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("binding", SdkValue::Bytes(vec![1; 16])),
            ("cursor", SdkValue::Bytes(vec![7; 32])),
        ]),
    )
    .unwrap();
    write_entity(
        &paths::project_record(&home, "cache", "site"),
        &SdkValue::map([("name", t("site"))]),
    )
    .unwrap();
    // a Sandbox on machine `ghost`, which has no record
    write_entity(
        &paths::sandbox_record(&home, "orphan"),
        &SdkValue::map([
            ("name", t("orphan")),
            ("project", t("cache/site")),
            ("machine", t("ghost")),
            ("id", t("orphan")),
        ]),
    )
    .unwrap();
    garbage(paths::machine_record(&home, "lab"));
    garbage(paths::store_record(&home, "bad"));
    garbage(paths::sandbox_record(&home, "worn"));

    // the home doctor answers; the bad records are its own record error
    let long = answer(&home, "home.doctor", vec![("detail", SdkValue::Bool(true))]);
    assert_eq!(status(&long), "error", "{long:?}");
    assert_eq!(long.get_text("check"), Some("home.record"), "{long:?}");
    let problems = list(long.get("evidence").unwrap(), "problems");
    for name in ["lab", "bad", "worn"] {
        assert!(
            problems
                .iter()
                .any(|row| row.get_text("name") == Some(name)),
            "{name}: {problems:?}"
        );
    }
    // its siblings are still nodes of their own; `ghost` is not a machine
    node(
        &long,
        &format!("machine:{}", layerfs_home::names::HOST_MACHINE),
    );
    node(&long, "store:cache");
    assert_eq!(
        node(&long, "machine:ghost").get_text("check"),
        Some("machine.provider")
    );
    if cfg!(feature = "machine") {
        node(&long, "machine:docker");
    }
    let machines = list(&long, "machines");
    assert!(!machines.is_empty(), "{long:?}");

    // a sibling's doctor is not refused for them
    let detail =
        |word: &'static str, name: &str| vec![("detail", SdkValue::Bool(true)), (word, t(name))];
    let cache = answer(&home, "store.doctor", detail("store", "cache"));
    assert_eq!(cache.get_text("id"), Some("store:cache"), "{cache:?}");
    // A machine named by a Sandbox appears as a missing-provider finding.
    let ghost = answer(&home, "machine.doctor", detail("machine", "ghost"));
    assert_eq!(ghost.get_text("check"), Some("machine.provider"));
    let _ = std::fs::remove_dir_all(home);
}
