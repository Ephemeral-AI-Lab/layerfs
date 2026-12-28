//! The run-folder names of Sandboxes (layerfs-project#180). A Sandbox is
//! `layerfs-<home id16>-<name>` (layerfs-project#752 c2), or the
//! `layerfs-<home id8>-<name>` a home made before c2 recorded (#980). A
//! record whose own name is not one of those, exactly (the `lfs-` prefix
//! before #180 included), or whose directory is
//! not that name under the run root, is neither used nor deleted: no
//! prefix is stripped from a recorded name. A record whose name this home
//! does not give names `sandbox remove` as its fix, and that remove takes
//! its records alone: its run folder and daemon process are left, and
//! `left` names both with the line that removes them: the process only
//! while the one its record identifies still runs, the folder as one shell
//! word (RV3 FAIL 4).
//!
//! A record this build does not read (a field missing, here `boot`) is
//! refused with `sandbox remove` as its fix, and that remove, forced or
//! not, takes its records alone with no signal sent (RV3 FAIL 2). The
//! native runtime is macOS only (RV3 FAIL 3), and so are these tests. A
//! forwarded record (a worker's Sandbox: forward, name, runtime, platform,
//! image) names no local daemon and is never read as an unread local one
//! (B10, the CUT3 regression).
//!
//! Nothing runs a daemon: a record names this test's own process.
#![cfg(target_os = "macos")]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::family::{remove, RemoveRequest, Removed};
use layerfs_sandbox::lifecycle::force_remove::local_host;
use layerfs_sandbox::lifecycle::serve::sandbox_name;
use layerfs_sandbox::record::reopen::{environment_name, recorded, recorded_daemon, Recorded};
use layerfs_sandbox::record::{DaemonRecord, Local};
use layerfs_sandbox::route::machine::Host;
use std::path::{Path, PathBuf};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A new home and its id.
fn new_home(tag: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("lfs-names-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    disk::private_dir(&dir).unwrap();
    let id = disk::ensure(&dir).unwrap().id;
    (dir, id)
}

/// The run-folder name this build gives Sandbox `s1` of the home `id`.
fn given(id: &str) -> String {
    format!("{}s1", names::provider_prefix(id))
}

/// Sandbox `s1`'s name before layerfs-project#180: `lfs-` and the home
/// id's first 8 digits.
fn before_180(id: &str) -> String {
    format!("lfs-{}-s1", &id[..8])
}

/// Sandbox `id` as its home records it once started: a native daemon, the
/// process `pid`, under the run-folder name `name` in `folder` (made here).
fn record(home: &Path, id: &str, name: &str, folder: &Path, pid: u32) -> DaemonRecord {
    let process = LocalProcess::observe(pid).unwrap();
    let daemon = DaemonRecord::local(Local {
        platform: "mac".to_owned(),
        name: name.to_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: folder.display().to_string(),
        process: Some((
            process.pid,
            process.start,
            format!("{:032x}", process.boot.unwrap()),
        )),
        port: Some(9),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    });
    std::fs::create_dir_all(folder).unwrap();
    write_record(
        &paths::sandbox_record(home, id),
        &SdkValue::map([
            ("name", t(id)),
            ("layout", SdkValue::Int(5)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t(id)),
            ("runtime", t("process")),
            ("environment", daemon.to_record()),
        ]),
    )
    .unwrap();
    daemon
}

/// Sandbox `id`'s record written again with its daemon record changed by
/// `change`.
fn rewrite(
    home: &Path,
    id: &str,
    daemon: &DaemonRecord,
    change: impl Fn(&str, SdkValue) -> Option<SdkValue>,
) {
    let SdkValue::Map(fields) = daemon.to_record() else {
        panic!("a daemon record is a map")
    };
    let fields = (fields.into_iter())
        .filter_map(|(name, value)| change(&name, value).map(|value| (name, value)))
        .collect();
    write_record(
        &paths::sandbox_record(home, id),
        &SdkValue::map([
            ("name", t(id)),
            ("layout", SdkValue::Int(5)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t(id)),
            ("runtime", t("process")),
            ("environment", SdkValue::Map(fields)),
        ]),
    )
    .unwrap();
}

/// `sandbox.remove(id, { force })`'s outcome, which must be `already_gone`:
/// its `left`, joined.
fn removed_alone(home: &Path, id: &str, force: bool) -> String {
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let request = RemoveRequest {
        name: id.to_owned(),
        force,
    };
    match remove(home, &mut events, &request, local, local_held) {
        Ok(Removed::AlreadyGone { left }) => left.join(" | "),
        Ok(Removed::Stopped { .. }) => panic!("Sandbox {id} was stopped"),
        Err(refusal) => panic!("Sandbox {id}: {refusal:?}"),
    }
}

/// Why `daemon` is not reopened as Sandbox `id`: always `InvalidInput`,
/// before anything it names is used or deleted.
fn refused(host: &Host, id: &str, daemon: &DaemonRecord) -> String {
    let refusal = match recorded(host, id, daemon) {
        Ok(_) => panic!("a record named {:?} was used", daemon.name()),
        Err(refusal) => refusal,
    };
    assert_eq!(refusal.code, "InvalidInput", "{}", refusal.message);
    assert!(
        refusal.message.contains("neither used nor deleted"),
        "{}",
        refusal.message
    );
    refusal.message
}

#[test]
fn a_record_holds_the_one_name_exactly() {
    let (home, id) = new_home("exact");
    let run = paths::run_root(&home);
    let me = std::process::id();
    let host = local_host(&home, "s1").unwrap();
    let (new, old) = (given(&id), before_180(&id));
    assert_eq!(sandbox_name(host.deploy(), "s1").unwrap(), new);

    // the name, in the folder of that name under the run root
    let folder = run.join(&new);
    let daemon = record(&home, "s1", &new, &folder, me);
    match recorded(&host, "s1", &daemon) {
        Ok(Recorded::Local { directory, .. }) => assert_eq!(directory, folder),
        // Linux has a second variant, a namespaces record
        #[allow(unreachable_patterns)]
        Ok(_) => panic!("{new}: not a local record"),
        Err(refusal) => panic!("{new}: {}", refusal.message),
    }

    // the name in another folder
    let daemon = record(&home, "s1", &new, &run.join(&old), me);
    refused(&host, "s1", &daemon);

    // any other name: the prefix before layerfs-project#180, another
    // prefix, another home's id, another Sandbox's name, and a name that
    // only ends in the name (so that stripping a prefix would have found it).
    // The name before c2 is the one other name taken (#980): only as its
    // own, exactly, in its own folder (`the_name_before_c2_is_taken_exactly`).
    let prefix = names::provider_prefix(&id);
    let nested = format!("{prefix}{new}");
    for name in [
        &old,
        &format!("other-{}-s1", &id[..16]),
        &format!("layerfs-{}-s1", "f".repeat(16)),
        &format!("layerfs-{}-s1", "f".repeat(8)),
        &format!("{prefix}s2"),
        &format!("{}s2", names::legacy_prefix(&id)),
        &nested,
        &"layerfs-s1".to_owned(),
        &"s1".to_owned(),
    ] {
        let daemon = record(&home, "s1", name, &run.join(name), me);
        let message = refused(&host, "s1", &daemon);
        assert!(message.contains(&format!("(as {name})")), "{message}");
        assert!(run.join(name).is_dir(), "{name}: its folder was removed");
    }

    // the name in a folder outside the run root
    let elsewhere = home.join("elsewhere").join(&new);
    let daemon = record(&home, "s1", &new, &elsewhere, me);
    refused(&host, "s1", &daemon);
    assert!(elsewhere.is_dir());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_record_with_a_name_this_home_does_not_give_is_removed_by_its_records() {
    let (home, id) = new_home("foreign");
    let run = paths::run_root(&home);
    let me = std::process::id();
    let host = local_host(&home, "s1").unwrap();
    let old = before_180(&id);
    let folder = run.join(&old);
    let daemon = record(&home, "s1", &old, &folder, me);
    let refusal = recorded(&host, "s1", &daemon).err().unwrap();
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs sandbox remove s1"),
        "{refusal:?}"
    );
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let request = RemoveRequest {
        name: "s1".to_owned(),
        force: false,
    };
    let left = match remove(&home, &mut events, &request, local, local_held).unwrap() {
        Removed::AlreadyGone { left } => left,
        Removed::Stopped { .. } => panic!("a record named {old} was stopped"),
    };
    let said = left.join(" | ");
    assert!(said.contains(&old), "{said}");
    assert!(said.contains(&folder.display().to_string()), "{said}");
    assert!(said.contains(&format!("kill {me};")), "{said}");
    assert!(!paths::sandbox_record(&home, "s1").exists());
    assert!(folder.is_dir(), "its run folder was removed");
    assert!(LocalProcess::observe(me).is_ok());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_foreign_records_left_names_its_process_only_while_it_is_the_same_one() {
    let (home, id) = new_home("foreign-gone");
    let me = std::process::id();
    let old = before_180(&id);
    // a folder whose path is not one shell word
    let folder = home.join("my runs").join(&old);
    let daemon = record(&home, "s1", &old, &folder, me);
    // the same id with another start time: a reused id, never offered to kill
    rewrite(&home, "s1", &daemon, |name, value| match (name, &value) {
        ("start", SdkValue::Text(start)) => {
            Some(t(&(start.parse::<u64>().unwrap() + 1).to_string()))
        }
        _ => Some(value),
    });
    let said = removed_alone(&home, "s1", false);
    assert!(!said.contains("kill"), "{said}");
    assert!(said.contains("is gone"), "{said}");
    let quoted = format!("rm -rf '{}'", folder.display());
    assert!(said.contains(&quoted), "{said}");
    assert!(folder.is_dir(), "its run folder was removed");
    assert!(LocalProcess::observe(me).is_ok());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_record_this_build_does_not_read_is_removed_by_its_records_without_a_signal() {
    for force in [false, true] {
        let (home, id) = new_home(&format!("unread-{force}"));
        let me = std::process::id();
        let host = local_host(&home, "s1").unwrap();
        let new = given(&id);
        let folder = paths::run_root(&home).join(&new);
        let daemon = record(&home, "s1", &new, &folder, me);
        // a record an earlier build wrote, without `boot`
        rewrite(&home, "s1", &daemon, |name, value| {
            (name != "boot").then_some(value)
        });
        let unread = layerfs_sandbox::record::SandboxRecord::read(&home, "s1")
            .unwrap()
            .and_then(|record| record.daemon().cloned())
            .unwrap();
        let refusal = recorded(&host, "s1", &unread).err().unwrap();
        assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
        assert_eq!(
            refusal.detail.get_text("fix"),
            Some("layerfs sandbox remove s1"),
            "{refusal:?}"
        );
        let said = removed_alone(&home, "s1", force);
        assert!(said.contains("not one this build reads"), "{said}");
        assert!(said.contains("no signal was sent"), "{said}");
        assert!(said.contains(&folder.display().to_string()), "{said}");
        assert!(!paths::sandbox_record(&home, "s1").exists());
        // the process its record names was not signalled: it is this one
        assert!(LocalProcess::observe(me).is_ok());
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// The record of Store `lab`'s daemon of a Sandbox whose run folder is
/// named `name`, in `folder`: a native daemon, the process `pid`.
fn daemon_record(name: &str, folder: &Path, pid: u32) -> DaemonRecord {
    let process = LocalProcess::observe(pid).unwrap();
    DaemonRecord::local(Local {
        platform: "mac".to_owned(),
        name: name.to_owned(),
        container: "cd".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: folder.display().to_string(),
        process: Some((
            process.pid,
            process.start,
            format!("{:032x}", process.boot.unwrap()),
        )),
        port: Some(9),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    })
    .of_store("lab", 16)
}

#[test]
fn a_daemon_record_under_the_name_before_c2_is_reopened() {
    // #980: a home made before layerfs-project#752 (c2) named its run
    // folders with the home id's first 8 hex digits. A daemon record under
    // that name, in that name's `daemon/<store>`, still reopens; another
    // name, or that name in another folder, is still neither used nor
    // deleted.
    let (home, id) = new_home("legacy-daemon");
    let run = paths::run_root(&home);
    let me = std::process::id();
    let host = local_host(&home, "s1").unwrap();
    let given = sandbox_name(host.deploy(), "s1").unwrap();
    let legacy = format!("{}s1", names::legacy_prefix(&id));
    assert_ne!(given, legacy, "this home gives the 16-hex name");
    for name in [&given, &legacy] {
        let folder = run.join(name).join("daemon").join("lab");
        let daemon = daemon_record(name, &folder, me);
        if let Err(refusal) = recorded_daemon(&host, "s1", &daemon) {
            panic!("{name}: {}", refusal.message);
        }
    }
    let foreign = format!("layerfs-{}-s1", "f".repeat(8));
    let other = format!("{}s2", names::legacy_prefix(&id));
    for (name, folder) in [
        (&foreign, run.join(&foreign)),
        (&other, run.join(&other)),
        (&legacy, run.join(&given)),
        (&given, run.join(&legacy)),
    ] {
        let daemon = daemon_record(name, &folder.join("daemon").join("lab"), me);
        let Err(refusal) = recorded_daemon(&host, "s1", &daemon) else {
            panic!("{name} in {}: used", folder.display());
        };
        assert_eq!(refusal.code, "InvalidInput", "{}", refusal.message);
        assert!(
            refusal.message.contains("neither used nor deleted"),
            "{}",
            refusal.message
        );
    }
    assert!(LocalProcess::observe(me).is_ok());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_new_daemons_folder_name_is_its_environments_recorded_name() {
    // #980: a daemon started in an environment that a home made before c2
    // recorded makes its `daemon/<store>` in that 8-hex folder and keeps
    // that name; a name this home does not give never names a folder.
    let (home, id) = new_home("environment-name");
    let run = paths::run_root(&home);
    let me = std::process::id();
    let host = local_host(&home, "s1").unwrap();
    let legacy = format!("{}s1", names::legacy_prefix(&id));
    let foreign = format!("layerfs-{}-s1", "f".repeat(8));
    for (name, folder) in [
        (given(&id), given(&id)),
        (legacy.clone(), legacy),
        (foreign, given(&id)),
    ] {
        let environment = record(&home, "s1", &name, &run.join(&name), me);
        let named = environment_name(&host, "s1", &environment).unwrap();
        assert_eq!(named, folder, "an environment recorded as {name}");
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn the_name_before_c2_is_taken_exactly() {
    // #980: an environment record under this home's 8-hex name is
    // reopened in the folder of that name; in the 16-hex folder, or as
    // another Sandbox's 8-hex name, it is neither used nor deleted.
    let (home, id) = new_home("legacy-environment");
    let run = paths::run_root(&home);
    let me = std::process::id();
    let host = local_host(&home, "s1").unwrap();
    let legacy = format!("{}s1", names::legacy_prefix(&id));
    let folder = run.join(&legacy);
    let daemon = record(&home, "s1", &legacy, &folder, me);
    match recorded(&host, "s1", &daemon) {
        Ok(Recorded::Local { directory, .. }) => assert_eq!(directory, folder),
        #[allow(unreachable_patterns)]
        Ok(_) => panic!("{legacy}: not a local record"),
        Err(refusal) => panic!("{legacy}: {}", refusal.message),
    }
    let daemon = record(&home, "s1", &legacy, &run.join(given(&id)), me);
    refused(&host, "s1", &daemon);
    let other = format!("{}s2", names::legacy_prefix(&id));
    let daemon = record(&home, "s1", &other, &run.join(&other), me);
    refused(&host, "s1", &daemon);
    assert!(run.join(&other).is_dir(), "{other}: its folder was removed");
    std::fs::remove_dir_all(home).unwrap();
}

/// The Workspace drain these tests pass: they mount no Workspace.
struct NoDrain;

impl layerfs_sandbox::lifecycle::serve::WorkspaceDrain for NoDrain {
    fn drain(
        &self,
        _host: &layerfs_sandbox::route::machine::Host,
        _path: &str,
        _turn: &layerfs_store::data::project::record::discovery::Guard,
    ) {
    }
}

/// The in-process runner `remove` takes (the workspace crate's dispatch in
/// the product): the Sandbox's own dispatch, with no Workspace to drain.
fn local(
    host: layerfs_sandbox::route::machine::Host,
    call: layerfs_sandbox::route::machine::Call,
) -> layerfs_home::reply::outcome::Outcome {
    layerfs_sandbox::route::machine::dispatch::call(host, call, &NoDrain)
}

/// The native close reusing the caller's discovery turn, as remove drives it.
fn local_held(
    host: layerfs_sandbox::route::machine::Host,
    call: layerfs_sandbox::route::machine::Call,
    turn: &layerfs_store::data::project::record::discovery::Guard,
) -> layerfs_home::reply::outcome::Outcome {
    let layerfs_sandbox::route::machine::Call::Close { force, held } = call else {
        return local(host, call);
    };
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(&host)?;
    layerfs_sandbox::lifecycle::serve::close_held(
        &host,
        force,
        held.as_deref().unwrap_or_default(),
        &NoDrain,
        &directory,
        turn,
    )
}
