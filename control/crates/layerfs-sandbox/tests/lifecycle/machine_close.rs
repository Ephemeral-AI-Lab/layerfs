//! The Sandbox side of `machine start` and `machine stop` (one root, one
//! build, 2026-12-09): the close of every Sandbox the home records on a
//! machine by its records ([`Reach::Ended`]), and the sweep a worker runs
//! when it starts serving, which closes every Sandbox of the machine's
//! previous worker. Each removes only the readable records of the
//! Sandboxes it closes and their run folders; what earlier builds left
//! (a folder with no record, an unreadable record, a retired tombstone, a
//! run-root folder no record owns) is skipped and reported, never removed.
//!
//! Nothing runs a machine or a daemon: records are written by hand, and a
//! `sleep` this test starts stands for a daemon.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_machine::{MachineUsers, Reach};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{DaemonRecord, Local};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn new_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-close-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    disk::private_dir(&dir).unwrap();
    disk::ensure(&dir).unwrap();
    dir
}

/// A started Sandbox `name` on machine `machine`, as the home records it,
/// with `more` fields.
fn started_on(home: &Path, machine: &str, name: &str, more: &[(&str, SdkValue)]) {
    let mut fields = vec![
        ("name", t(name)),
        ("layout", SdkValue::Int(5)),
        ("machine", t(machine)),
        ("id", t(name)),
        ("platform", t("lima")),
        ("runtime", t("namespaces")),
        ("backend", t("namespaces")),
    ];
    fields.extend(more.iter().cloned());
    let record = SdkValue::Map(fields.into_iter().map(|(n, v)| (n.to_owned(), v)).collect());
    write_record(&paths::sandbox_record(home, name), &record).unwrap();
}

/// The leftovers of earlier builds a close must skip, under `home`: a
/// Sandbox folder with no record, one whose record does not parse, and
/// machine `dev`'s retired tombstones folder. Their paths.
fn junk(home: &Path) -> Vec<PathBuf> {
    let empty = paths::sandbox_dir(home, "empty");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(empty.join("carried"), b"{}").unwrap();
    let unread = paths::sandbox_dir(home, "unread");
    std::fs::create_dir_all(&unread).unwrap();
    std::fs::write(unread.join("record.json"), b"{ not json").unwrap();
    let retired = home.join("machine/dev/sandbox-retired");
    std::fs::create_dir_all(&retired).unwrap();
    std::fs::write(retired.join("old.json"), b"{}").unwrap();
    vec![
        empty.join("carried"),
        unread.join("record.json"),
        retired.join("old.json"),
    ]
}

/// A close by the records (a start that replaced the worker, or a stop
/// once the provider stopped it) removes the home record of each Sandbox
/// on the machine, and only those; it succeeds with the leftovers of
/// earlier builds there, skips them (a sentence of `left` for each
/// unreadable one) and leaves them as they were.
#[test]
fn a_close_by_records_removes_each_sandbox_on_the_machine_and_skips_leftovers() {
    let home = new_root("ended");
    started_on(&home, "dev", "a", &[]);
    started_on(&home, "dev", "b", &[]);
    started_on(&home, "other", "c", &[]);
    let junk = junk(&home);
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(&home, "dev", Reach::Ended, &mut events).unwrap();
    assert_eq!(closed.closed, ["a", "b"], "{closed:?}");
    assert!(!paths::sandbox_dir(&home, "a").exists());
    assert!(!paths::sandbox_dir(&home, "b").exists());
    assert!(
        paths::sandbox_record(&home, "c").is_file(),
        "another machine's"
    );
    for path in &junk {
        assert!(path.is_file(), "{} was kept", path.display());
    }
    let left = closed.left.join(" | ");
    assert!(left.contains("Sandbox folder unread"), "{left}");
    // again: nothing more on it, the leftovers still kept
    let again = close(&home, "dev", Reach::Ended, &mut events).unwrap();
    assert!(again.closed.is_empty(), "{again:?}");
    for path in &junk {
        assert!(path.is_file(), "{} was kept", path.display());
    }
    std::fs::remove_dir_all(home).unwrap();
}

/// An unchanged `machine.start` ([`Reach::Lost`]) closes only the Sandboxes
/// the machine's worker answers it no longer holds: with no worker that
/// answers, it cannot tell, so every record stays and nothing is named,
/// not even the leftovers a start or stop reports.
#[test]
fn a_lost_sweep_with_no_answer_keeps_every_record_and_names_nothing() {
    let home = new_root("lost");
    started_on(&home, "dev", "a", &[]);
    let junk = junk(&home);
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(&home, "dev", Reach::Lost, &mut events).unwrap();
    assert!(closed.closed.is_empty(), "{closed:?}");
    assert!(closed.left.is_empty(), "{closed:?}");
    assert!(paths::sandbox_record(&home, "a").is_file(), "a stays");
    for path in &junk {
        assert!(path.is_file(), "{} was kept", path.display());
    }
    std::fs::remove_dir_all(home).unwrap();
}

/// A worker's record of Sandbox `name` under `root`, its environment
/// process `process`, in a run folder (made here) whose `owner` marker
/// names it and is older than a start's window.
fn worker_record(root: &Path, name: &str, process: LocalProcess) -> PathBuf {
    let (folder, daemon) = run_folder(root, name, process);
    write_record(
        &paths::sandbox_record(root, name),
        &SdkValue::map([
            ("name", t(name)),
            ("layout", SdkValue::Int(5)),
            ("environment", daemon.to_record()),
        ]),
    )
    .unwrap();
    folder
}

/// Sandbox `name`'s run folder under `root` (made here) and the record of
/// its environment `process`: the folder's `owner` marker names its
/// record folder (made here too) and is older than a start's window.
fn run_folder(root: &Path, name: &str, process: LocalProcess) -> (PathBuf, DaemonRecord) {
    let folder = paths::run_root(root).join(format!("layerfs-0123abcd-{name}"));
    std::fs::create_dir_all(folder.join("overlay")).unwrap();
    std::fs::write(folder.join("daemon.log"), b"x").unwrap();
    let daemon = DaemonRecord::local(Local {
        platform: "linux".to_owned(),
        name: format!("layerfs-0123abcd-{name}"),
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
    std::fs::create_dir_all(paths::sandbox_dir(root, name)).unwrap();
    let records = std::fs::canonicalize(root.join("sandbox")).unwrap();
    let owner = folder.join("owner");
    std::fs::write(&owner, records.join(name).as_os_str().as_encoded_bytes()).unwrap();
    (std::fs::File::open(&owner).unwrap())
        .set_modified(SystemTime::now() - Duration::from_secs(600))
        .unwrap();
    (folder, daemon)
}

/// Fills `folder` with more entries than one sweep's bound removes.
fn more_than_a_sweep(folder: &Path) {
    let files = layerfs_sandbox::record::sweep::BOUNDS.entries + 500;
    for d in 0..=files / 1000 {
        let dir = folder.join("tmp").join(format!("d{d}"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..1000 {
            std::fs::write(dir.join(f.to_string()), b"").unwrap();
        }
    }
}

/// `<folder>.root`, a run folder's private root.
fn private_root(folder: &Path) -> PathBuf {
    let mut root = folder.as_os_str().to_owned();
    root.push(".root");
    PathBuf::from(root)
}

/// What a create of Sandbox `name` checks first (namespaces `Validate`:
/// "namespaces Sandbox path exists"): neither its run folder nor its
/// private root is there.
fn free_to_create(folder: &Path) -> bool {
    !folder.exists() && !private_root(folder).exists()
}

/// A closed Sandbox's run folder goes whole, however many entries it holds
/// (more than one sweep's bound: a big `tmp/` left `owner` and `tmp` behind
/// in the migration of 2026-12-09), and so does its empty private root, so
/// a create of the same name finds neither; another Sandbox's run folder
/// and private root stay. Both closes do it: a worker's start
/// (`sweep::worker_start`) and a close by the records on the side whose
/// run root holds it (`Reach::Ended`).
#[test]
fn a_closed_sandbox_s_run_folder_and_private_root_go_whole_so_its_name_is_free_again() {
    let root = new_root("whole");
    let gone = || {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let seen = LocalProcess::observe(child.id()).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        seen
    };
    let run = worker_record(&root, "work", gone());
    more_than_a_sweep(&run);
    std::fs::create_dir(private_root(&run)).unwrap();
    // another Sandbox's run folder (its owner is not this side's record) and
    // its private root
    let other = paths::run_root(&root).join("layerfs-0123abcd-work2");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("owner"), b"/elsewhere/sandbox/work2").unwrap();
    std::fs::write(other.join("notes"), b"x").unwrap();
    std::fs::create_dir(private_root(&other)).unwrap();

    let swept = layerfs_sandbox::record::sweep::worker_start(&root);
    assert!(swept.failed.is_empty(), "{:?}", swept.failed);
    assert!(
        free_to_create(&run),
        "{} or its .root is left",
        run.display()
    );
    assert!(!paths::sandbox_dir(&root, "work").exists());
    assert!(other.join("notes").is_file() && private_root(&other).is_dir());

    // a close by the records of a Sandbox whose run folder is in this
    // home's run root (its runtime ran in this process)
    let (run, daemon) = run_folder(&root, "a", gone());
    more_than_a_sweep(&run);
    std::fs::create_dir(private_root(&run)).unwrap();
    started_on(&root, "dev", "a", &[("environment", daemon.to_record())]);
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(&root, "dev", Reach::Ended, &mut events).unwrap();
    assert_eq!(closed.closed, ["a"], "{closed:?}");
    assert!(
        free_to_create(&run),
        "{} or its .root is left",
        run.display()
    );
    assert!(other.join("notes").is_file() && private_root(&other).is_dir());
    std::fs::remove_dir_all(root).unwrap();
}

/// A worker that starts serving closes every Sandbox of the previous
/// worker it has a readable record of: a process its record names that
/// still runs is ended (matched by pid, start time and boot), then its run
/// folder and its record folder go. What it cannot tell is a Sandbox's (a
/// folder with no record, an unreadable record) and a run-root folder no
/// record owns (an earlier build's `saved-*-home`) are kept and logged.
#[test]
fn a_starting_worker_closes_the_previous_worker_s_sandboxes_and_keeps_leftovers() {
    let root = new_root("worker");
    // one whose environment ended with the previous worker
    let mut ended = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let gone_process = LocalProcess::observe(ended.id()).unwrap();
    ended.kill().unwrap();
    ended.wait().unwrap();
    let gone = worker_record(&root, "gone", gone_process);
    // one whose environment still runs (an orphan of the previous worker)
    let mut orphan = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let orphan_process = LocalProcess::observe(orphan.id()).unwrap();
    assert!(orphan_process.alive());
    let live = worker_record(&root, "live", orphan_process);
    // leftovers of earlier builds
    let aside = paths::sandbox_dir(&root, "aside");
    std::fs::create_dir_all(&aside).unwrap();
    std::fs::write(aside.join("carried"), b"{}").unwrap();
    let unread = paths::sandbox_dir(&root, "unread");
    std::fs::create_dir_all(&unread).unwrap();
    std::fs::write(unread.join("record.json"), b"{ not json").unwrap();
    let saved = paths::run_root(&root).join("saved-1-home");
    std::fs::create_dir_all(&saved).unwrap();
    std::fs::write(saved.join("notes"), b"x").unwrap();

    let swept = layerfs_sandbox::record::sweep::worker_start(&root);
    assert!(swept.failed.is_empty(), "{swept:?}");
    assert!(!paths::sandbox_dir(&root, "gone").exists());
    assert!(!gone.exists(), "its run folder goes");
    assert!(!paths::sandbox_dir(&root, "live").exists());
    assert!(!live.exists(), "its run folder goes");
    // the orphan was ended
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = orphan.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < until, "the orphan still runs");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success(), "{status:?}");
    // the leftovers stay as they were, each kept one logged
    assert!(aside.join("carried").is_file());
    assert!(unread.join("record.json").is_file());
    assert!(saved.join("notes").is_file());
    let log = std::fs::read_to_string(root.join("log/sweep.jsonl")).unwrap_or_default();
    assert!(log.contains(r#""outcome":"kept""#), "{log}");
    // a second start finds nothing more to close
    let again = layerfs_sandbox::record::sweep::worker_start(&root);
    assert!(again.failed.is_empty(), "{again:?}");
    assert!(aside.join("carried").is_file() && saved.join("notes").is_file());
    std::fs::remove_dir_all(root).unwrap();
}

/// [`worker_record`] as LayerFS 2.0.1 wrote it (records layout 4): its init
/// stages `outer` and `inner` (none for a record that names no inner one),
/// and one Store's daemon.
fn worker_record_4(
    root: &Path,
    name: &str,
    outer: LocalProcess,
    inner: Option<LocalProcess>,
) -> PathBuf {
    let (_, store) = run_folder(root, name, inner.unwrap_or(outer));
    let (run, mut daemon) = run_folder(root, name, outer);
    if let Some(inner) = inner {
        daemon = daemon.with_inner(inner.pid, inner.start);
    }
    let folder = paths::sandbox_dir(root, name);
    let of_store = layerfs_sandbox::record::discovery::daemon_dir(&folder, "app");
    std::fs::create_dir_all(&of_store).unwrap();
    write_record(&of_store.join("record.json"), &store.to_record()).unwrap();
    write_record(
        &paths::sandbox_record(root, name),
        &SdkValue::map([
            ("name", t(name)),
            ("machine", t("docker")),
            ("layout", SdkValue::Int(4)),
            ("backend", t("namespaces")),
            ("runtime_id", t("ab")),
            ("environment", daemon.to_record()),
        ]),
    )
    .unwrap();
    run
}

/// After an update (layerfs#1939) `machine start` stops the old worker, closes
/// the home's records and starts a worker of the new build. That worker closes
/// a Sandbox an earlier build recorded once its init stages are gone, so its
/// name can be created again: `updated`, whose home record the same start
/// removed, and `stuck`, whose home record LayerFS 2.0.2 removed before and
/// whose daemon record cannot be read. One whose record names another
/// Sandbox's run folder keeps both.
#[test]
fn an_update_frees_the_names_of_an_earlier_build_s_sandboxes() {
    let (home, root) = (new_root("update-home"), new_root("update-worker"));
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let gone = || LocalProcess::observe(child.id()).unwrap();
    let runs = [
        worker_record_4(&root, "updated", gone(), Some(gone())),
        worker_record_4(&root, "stuck", gone(), Some(gone())),
    ];
    let unread = paths::sandbox_dir(&root, "stuck").join("daemon/app/record.json");
    std::fs::write(&unread, b"7").unwrap();
    let shared = worker_record_4(&root, "shared", gone(), Some(gone()));
    std::fs::write(shared.join("owner"), b"/elsewhere/sandbox/shared").unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    for run in &runs {
        std::fs::create_dir(private_root(run)).unwrap();
    }
    write_record(
        &paths::sandbox_record(&home, "updated"),
        &SdkValue::map([
            ("name", t("updated")),
            ("layout", SdkValue::Int(4)),
            ("machine", t("dev")),
            ("id", t("updated")),
            ("runtime", t("namespaces")),
        ]),
    )
    .unwrap();
    // what `sandbox create` reads on the worker, and refuses
    let recorded = |name: &str| {
        layerfs_sandbox::record::discovery::started(&paths::sandbox_dir(&root, name))
            .map(|found| found.is_some())
            .map_err(|refusal| refusal.code)
    };
    assert_eq!(recorded("updated"), Err("Unsupported".to_owned()));
    assert_eq!(recorded("stuck"), Err("Unsupported".to_owned()));

    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(&home, "dev", Reach::Ended, &mut events).unwrap();
    assert_eq!(closed.closed, ["updated"], "{closed:?}");
    layerfs_sandbox::record::sweep::worker_start(&root);
    for (name, run) in ["updated", "stuck"].iter().zip(&runs) {
        assert_eq!(recorded(name), Ok(false), "{name} is still taken");
        assert!(!paths::sandbox_dir(&root, name).exists(), "{name}");
        assert!(free_to_create(run), "{} is left", run.display());
    }
    assert!(paths::sandbox_record(&root, "shared").is_file());
    assert!(shared.join("daemon.log").is_file());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// A worker start leaves an earlier-layout record entirely alone (#1732)
/// until its Sandbox is proven ended: neither init stage is signalled, and its
/// run folder and record stay, while one of them still runs, when it names no
/// inner one, and for the retired docker backend. It guards what worked
/// before #1939 too.
#[test]
fn worker_start_leaves_an_outdated_record_not_proven_ended_untouched() {
    let root = new_root("outdated");
    let sleep = || {
        std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap()
    };
    let (mut child, mut ended) = (sleep(), sleep());
    let live = || LocalProcess::observe(child.id()).unwrap();
    let gone = || LocalProcess::observe(ended.id()).unwrap();
    let runs = [
        worker_record_4(&root, "outer", live(), Some(gone())),
        worker_record_4(&root, "inner", gone(), Some(live())),
        worker_record_4(&root, "unnamed", gone(), None),
        worker_record_4(&root, "docker", gone(), Some(gone())),
    ];
    let docker = paths::sandbox_record(&root, "docker");
    let text = std::fs::read_to_string(&docker).unwrap();
    let text = text.replace(r#""backend":"namespaces""#, r#""backend":"docker""#);
    std::fs::write(&docker, text).unwrap();
    ended.kill().unwrap();
    ended.wait().unwrap();
    let swept = layerfs_sandbox::record::sweep::worker_start(&root);
    assert!(swept.failed.is_empty(), "{:?}", swept.failed);
    assert!(
        child.try_wait().unwrap().is_none(),
        "the live process named by a layout-4 record was signalled"
    );
    let names = ["outer", "inner", "unnamed", "docker"];
    for (name, run) in names.iter().zip(&runs) {
        assert!(run.join("daemon.log").is_file(), "{name}: its run folder");
        assert!(paths::sandbox_record(&root, name).is_file(), "{name}");
    }
    child.kill().unwrap();
    child.wait().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_machine_close_skips_a_sandbox_with_a_live_operation() {
    let home = new_root("busy");
    started_on(&home, "dev", "busy", &[]);
    let dir = paths::sandbox_dir(&home, "busy");
    let turn = layerfs_sandbox::record::discovery::guard(&dir).unwrap();
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    for reach in [Reach::Ended, Reach::Worker, Reach::Native, Reach::Lost] {
        let closed = close(&home, "dev", reach, &mut events).unwrap();
        assert!(closed.closed.is_empty());
        assert_eq!(closed.left.is_empty(), reach == Reach::Lost);
        assert!(paths::sandbox_record(&home, "busy").is_file());
    }
    drop(turn);
    assert_eq!(
        close(&home, "dev", Reach::Ended, &mut events)
            .unwrap()
            .closed,
        ["busy"]
    );
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn an_unusable_lock_does_not_abort_other_machine_closes() {
    let home = new_root("bad-lock");
    let stale = paths::sandbox_dir(&home, &"x".repeat(255));
    std::fs::create_dir_all(&stale).unwrap();
    for (machine, name) in [("dev", "blocked"), ("other", "unrelated")] {
        started_on(&home, machine, name, &[]);
        let dir = paths::sandbox_dir(&home, name);
        std::fs::create_dir(layerfs_sandbox::record::discovery::turn_path(&dir)).unwrap();
    }
    started_on(&home, "dev", "ready", &[]);
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(&home, "dev", Reach::Ended, &mut events).unwrap();
    assert_eq!(closed.closed, ["ready"]);
    assert_eq!(closed.left.len(), 1, "{closed:?}");
    assert!(closed.left[0].contains("blocked"));
    assert!(stale.is_dir());
    for name in ["blocked", "unrelated"] {
        assert!(paths::sandbox_record(&home, name).is_file());
    }
    let _ = std::fs::remove_dir_all(home);
}
