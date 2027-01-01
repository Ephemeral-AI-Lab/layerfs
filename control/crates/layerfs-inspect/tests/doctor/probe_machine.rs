//! The machine probe (layerfs-project#227 §2.3): `machine.provider`,
//! `machine.daemon`, `machine.bundle` and `machine.disk`, against saved
//! records and a fake provider (its answers, judged by
//! `provider::judge`). Rewritten from `doctor_machine_target.rs`,
//! `doctor_fixes_host_machine.rs` and `host.rs`'s host daemon case: their
//! detection is kept, their fix lines are `no_fix_reason`s now. The probe
//! writes nothing in the home.
#![cfg(feature = "machine")]
use layerfs_home::disk::{paths, write_entity};
use layerfs_home::names::HOST_MACHINE;
use layerfs_inspect::doctor::probe::machine::install::{bundle_at, host_daemon};
use layerfs_inspect::doctor::probe::machine::provider::{judge, Judged};
use layerfs_inspect::doctor::probe::machine::share;
use layerfs_inspect::doctor::probe::{self, Options, Probe};
use layerfs_inspect::doctor::verdict::{Reason, Status, Verdict};
use layerfs_inspect::home::get::Build;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_machine::platform::{Code, MachineError, State, Status as Provider};
use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A made home.
fn home() -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let home =
        std::env::temp_dir().join(format!("layerfs-probe-machine-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    layerfs_home::disk::ensure(&home).unwrap();
    home
}

fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            result.extend(contents(&path));
        } else if path.is_file() {
            result.insert(path.clone(), std::fs::read(path).unwrap());
        }
    }
    result
}

/// Machine `name`'s verdict with `options`; the home is left as it was.
fn machine_with(home: &Path, name: &str, options: &Options) -> Verdict {
    let node = Node::new(Id::new(Kind::Machine, name));
    let probe = Probe {
        home,
        node: &node,
        options,
        deadline: Instant::now() + probe::budget(Kind::Machine),
    };
    let before = contents(home);
    let found = probe::probe(&probe);
    assert_eq!(before, contents(home), "the probe wrote in the home");
    shape(&found);
    found
}

fn machine(home: &Path, name: &str) -> Verdict {
    machine_with(home, name, &Options::default())
}

/// The contract of every verdict of a machine.
fn shape(found: &Verdict) {
    match found.status {
        Status::Ok => assert_eq!(found.evidence, SdkValue::Null),
        Status::NotChecked => assert!(found.reason.is_some(), "{found:?}"),
        status => {
            let check = probe::check_of(found.check.unwrap()).unwrap();
            assert_eq!(check.kind, Kind::Machine, "{found:?}");
            assert!(check.statuses.contains(&status), "{found:?}");
            assert!(found.message.as_deref().is_some_and(|m| !m.is_empty()));
            assert_ne!(found.evidence, SdkValue::Null, "{found:?}");
            if status != Status::Notice {
                assert!(
                    found.remedy.is_none() && found.no_fix_reason.is_some(),
                    "{found:?}"
                );
            }
        }
    }
}

fn is(found: &Verdict, status: Status, check: &str) {
    assert_eq!(
        (found.status, found.check),
        (status, Some(check)),
        "{found:?}"
    );
}

fn record(home: &Path, name: &str, fields: Vec<(&str, SdkValue)>) {
    let value = SdkValue::Map(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect());
    write_entity(&paths::machine_record(home, name), &value).unwrap();
}

fn lima(name: &str) -> Vec<(&'static str, SdkValue)> {
    vec![
        ("name", t(name)),
        ("platform", t("lima")),
        ("vm_name", t(&format!("layerfs-0123456789abcdef-{name}"))),
    ]
}

#[test]
fn a_machine_a_record_names_with_no_record_is_a_provider_error() {
    let home = home();
    let found = machine(&home, "ghost");
    is(&found, Status::Error, "machine.provider");
    assert_eq!(found.evidence.get_text("record"), Some("absent"));
    assert!(found.message.as_deref().unwrap().contains("has no record"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_unreadable_record_is_a_provider_error_naming_its_file() {
    let home = home();
    let file = paths::machine_record(&home, "vm1");
    layerfs_home::disk::private_dir(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "{not json").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let found = machine(&home, "vm1");
    is(&found, Status::Error, "machine.provider");
    assert_eq!(
        found.evidence.get_text("path"),
        Some(file.display().to_string().as_str())
    );
    assert!(found.evidence.get_text("code").is_some());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_running_operation_is_busy_and_an_unresolved_one_an_error() {
    let home = home();
    let live = layerfs_home::record::intent::Op::begin("machine.start", "start", SdkValue::Null);
    let mut fields = lima("vm1");
    fields.push(("op", live.unwrap().to_record().clone()));
    record(&home, "vm1", fields);
    let busy = machine(&home, "vm1");
    assert_eq!(busy.status, Status::NotChecked);
    assert_eq!(
        (busy.reason, busy.check),
        (Some(Reason::Busy), Some("machine.provider"))
    );
    let dead = SdkValue::map([
        ("id", t("op-00000000000000aa")),
        ("name", t("machine.start")),
        ("phase", t("start")),
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
        ("uncertain", SdkValue::Bool(true)),
    ]);
    let mut fields = lima("vm1");
    fields.push(("op", dead));
    record(&home, "vm1", fields);
    let found = machine(&home, "vm1");
    is(&found, Status::Error, "machine.provider");
    assert!(
        found.message.as_deref().unwrap().contains("is not known"),
        "{found:?}"
    );
    assert_eq!(found.evidence.get_text("standing"), Some("unresolved"));
    assert_eq!(found.evidence.get_text("phase"), Some("start"));
    let reason = found.no_fix_reason.as_deref().unwrap();
    assert!(
        reason.contains("machine write")
            && reason.contains("machine start")
            && reason.contains("machine remove")
            && reason.contains("read calls leave `op` untouched"),
        "{found:?}"
    );
    assert!(
        !reason.contains("live read") && !reason.contains("machine get"),
        "{found:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_removed_platform_or_a_record_with_no_vm_is_a_provider_error() {
    let home = home();
    record(
        &home,
        "fc",
        vec![("name", t("fc")), ("platform", t("firecracker"))],
    );
    let found = machine(&home, "fc");
    is(&found, Status::Error, "machine.provider");
    assert_eq!(found.evidence.get_text("code"), Some("Unsupported"));
    assert_eq!(found.evidence.get_text("platform"), Some("firecracker"));
    record(
        &home,
        "old",
        vec![("name", t("old")), ("platform", t("lima"))],
    );
    let found = machine(&home, "old");
    is(&found, Status::Error, "machine.provider");
    assert_eq!(found.evidence.get("vm_name"), Some(&SdkValue::Null));
    std::fs::remove_dir_all(home).unwrap();
}

fn status(kernel: Option<State>, free: Option<u64>) -> Provider {
    Provider {
        state: kernel.unwrap_or(State::Stopped),
        kernel,
        worker: None,
        free_disk: free,
        tool_version: Some("29.0".to_owned()),
        down_reason: kernel
            .is_none()
            .then(|| "Cannot connect to the Docker daemon".to_owned()),
    }
}

/// The verdict of a fake provider's `answer`.
fn judged(answer: Result<Provider, MachineError>, expired: bool) -> Verdict {
    match judge("docker", "layerfs-0123456789abcdef-docker", answer, expired) {
        Judged::Found(verdict) => {
            shape(&verdict);
            verdict
        }
        Judged::Runs(free) => panic!("runs, {free:?}"),
    }
}

#[test]
fn the_provider_s_answers_map_to_machine_provider() {
    // a container engine that does not answer
    let down = judged(Ok(status(None, None)), false);
    is(&down, Status::Error, "machine.provider");
    assert_eq!(
        down.message.as_deref(),
        Some("Cannot connect to the Docker daemon")
    );
    assert_eq!(down.evidence.get("state"), Some(&SdkValue::Null));
    assert!(down
        .no_fix_reason
        .as_deref()
        .unwrap()
        .contains("container engine"));
    // no VM, a broken one, a stopped one
    let missing = judged(Ok(status(Some(State::Missing), None)), false);
    is(&missing, Status::Error, "machine.provider");
    assert!(missing
        .message
        .as_deref()
        .unwrap()
        .contains("layerfs-0123456789abcdef-docker"));
    assert_eq!(missing.evidence.get_text("state"), Some("missing"));
    let failed = judged(Ok(status(Some(State::Failed), None)), false);
    is(&failed, Status::Error, "machine.provider");
    let stopped = judged(Ok(status(Some(State::Stopped), None)), false);
    is(&stopped, Status::Notice, "machine.provider");
    assert_eq!(stopped.evidence.get_text("tool_version"), Some("29.0"));
    // it runs: the disk's free bytes go on to machine.disk
    let runs = judge(
        "docker",
        "vm",
        Ok(status(Some(State::Running), Some(7))),
        false,
    );
    assert_eq!(runs, Judged::Runs(Some(7)));
    // a host that cannot run the provider, a failure, a lost or late answer
    let unsupported = MachineError::missing("docker is not installed", vec!["tool:docker".into()]);
    let found = judged(Err(unsupported), false);
    is(&found, Status::Error, "machine.provider");
    assert_eq!(found.evidence.get_text("code"), Some("Unsupported"));
    let found = judged(Err(MachineError::new(Code::Failed, "exit 71")), false);
    is(&found, Status::Error, "machine.provider");
    assert_eq!(found.message.as_deref(), Some("exit 71"));
    let lost = judged(Err(MachineError::new(Code::Unknown, "no answer")), false);
    assert_eq!(
        (lost.status, lost.reason),
        (Status::NotChecked, Some(Reason::Lost))
    );
    let late = judged(Err(MachineError::new(Code::Failed, "killed")), true);
    assert_eq!(
        (late.status, late.reason),
        (Status::NotChecked, Some(Reason::Timeout))
    );
}

/// A daemon file at `path` stamped with `commit`, mode `mode`.
fn daemon_file(path: &Path, commit: &str, mode: u32) {
    std::fs::write(
        path,
        format!("binary layerfs-build-identity:{commit}:clean more"),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn the_host_machine_s_daemon_is_checked_against_this_build() {
    let home = home();
    let ours = "1111111111111111111111111111111111111111";
    let theirs = "2222222222222222222222222222222222222222";
    // the host daemon is the one beside the CLI; a test binary has none, so
    // LAYERFS_BUILD names a build folder holding it (no record does: an
    // older home's `daemon` is ignored, as the one recorded here)
    let build = home.join("build");
    let daemon = match cfg!(target_os = "linux") {
        true => build
            .join("bundle")
            .join(format!("linux-{}", std::env::consts::ARCH)),
        false => build.join("bin"),
    }
    .join("layerfs-daemon");
    std::fs::create_dir_all(daemon.parent().unwrap()).unwrap();
    daemon_file(&daemon, theirs, 0o755);
    let shown = daemon.display().to_string();
    std::env::set_var("LAYERFS_BUILD", &build);
    let fields = |extra: Vec<(&'static str, SdkValue)>| {
        let mut all = vec![
            ("name", t(HOST_MACHINE)),
            ("platform", t("host")),
            ("daemon", t("/an/older/home/s/layerfs-daemon")),
        ];
        all.extend(extra);
        all
    };
    record(&home, HOST_MACHINE, fields(vec![]));
    let with = |commit: &'static str| Options {
        build: Build {
            commit: Some(commit),
            dirty: false,
        },
        ..Options::default()
    };
    // another commit: a warning, in home.get's DaemonMismatch words
    let other = machine_with(&home, HOST_MACHINE, &with(ours));
    is(&other, Status::Warning, "machine.daemon");
    assert!(other
        .message
        .as_deref()
        .unwrap()
        .contains("was built from 22222222, this build from 11111111"));
    assert_eq!(other.evidence.get_text("source"), Some("env:LAYERFS_BUILD"));
    assert_eq!(other.evidence.get_text("path"), Some(shown.as_str()));
    assert_eq!(other.evidence.get_text("commit"), Some(theirs));
    assert_eq!(other.evidence.get("matches"), Some(&SdkValue::Bool(false)));
    // A matching or unknown build clears the daemon check. A WSL host
    // can still have a sharing notice, which outranks a stopped provider.
    assert_eq!(host_daemon(with(theirs).build), None);
    assert_eq!(host_daemon(Options::default().build), None);
    let sharing = share::check();
    let expected = sharing.clone().unwrap_or_else(Verdict::ok);
    assert_eq!(machine_with(&home, HOST_MACHINE, &with(theirs)), expected);
    assert_eq!(machine(&home, HOST_MACHINE), expected);
    // stopped on purpose: a notice
    record(&home, HOST_MACHINE, fields(vec![("state", t("stopped"))]));
    let stopped = machine(&home, HOST_MACHINE);
    if let Some(notice) = sharing {
        assert_eq!(stopped, notice);
    } else {
        is(&stopped, Status::Notice, "machine.provider");
    }
    // its daemon outranks the notice
    let found = machine_with(&home, HOST_MACHINE, &with(ours));
    is(&found, Status::Warning, "machine.daemon");
    record(&home, HOST_MACHINE, fields(vec![]));
    // a daemon that cannot run, or is not there: a warning (no record
    // chose it)
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o644)).unwrap();
    let plain = machine(&home, HOST_MACHINE);
    is(&plain, Status::Warning, "machine.daemon");
    assert!(plain
        .message
        .as_deref()
        .unwrap()
        .contains("is not executable"));
    std::fs::remove_file(&daemon).unwrap();
    let gone = machine(&home, HOST_MACHINE);
    std::env::remove_var("LAYERFS_BUILD");
    is(&gone, Status::Warning, "machine.daemon");
    assert_eq!(gone.evidence.get("present"), Some(&SdkValue::Bool(false)));
    assert_eq!(gone.evidence.get_text("path"), Some(shown.as_str()));
    std::fs::remove_dir_all(home).unwrap();
}

fn executable(path: &Path) {
    std::fs::write(path, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_worker_machine_s_bundle_must_be_this_version_s_and_complete() {
    let dir = home().join("bundle");
    std::fs::create_dir_all(&dir).unwrap();
    let missing = bundle_at(&dir).unwrap();
    shape(&missing);
    is(&missing, Status::Error, "machine.bundle");
    assert_eq!(missing.evidence.get_text("manifest"), Some("missing"));
    let manifest = |version: &str| {
        SdkValue::map([
            ("version", t(version)),
            ("platform", t(&format!("linux-{}", std::env::consts::ARCH))),
            ("hash", t(&"a".repeat(64))),
        ])
    };
    let file = dir.join("bundle.json");
    layerfs_home::disk::write_record(&file, &manifest("0.0.0-other")).unwrap();
    let other = bundle_at(&dir).unwrap();
    is(&other, Status::Error, "machine.bundle");
    assert_eq!(
        other.evidence.get_text("found_version"),
        Some("0.0.0-other")
    );
    layerfs_home::disk::write_record(&file, &manifest(env!("CARGO_PKG_VERSION"))).unwrap();
    for program in ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"] {
        executable(&dir.join(program));
    }
    let lacking = bundle_at(&dir).unwrap();
    is(&lacking, Status::Error, "machine.bundle");
    let image = layerfs_machine::IMAGE_ARCHIVE;
    assert_eq!(
        lacking.evidence.get("missing"),
        Some(&SdkValue::List(vec![t(image)]))
    );
    std::fs::write(dir.join(image), "tar").unwrap();
    assert_eq!(bundle_at(&dir), None);
    std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[test]
fn a_nearly_full_data_disk_is_a_machine_disk_warning() {
    use layerfs_inspect::doctor::probe::machine::disk::room;
    let found = room(
        "machine.disk",
        "its data disk",
        1234,
        vec![("machine", t("docker"))],
    );
    let found = found.unwrap();
    shape(&found);
    is(&found, Status::Warning, "machine.disk");
    assert!(found
        .message
        .as_deref()
        .unwrap()
        .starts_with("its data disk has "));
    assert_eq!(found.evidence.get_int("disk_free_bytes"), Some(1234));
    assert_eq!(
        room("machine.disk", "its data disk", 100 << 30, Vec::new()),
        None
    );
}
