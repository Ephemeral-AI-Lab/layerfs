//! `project.init` into a Store on this host and into one on the worker,
//! stopped at each stage boundary: check, send (to a worker only), install
//! (the Store transaction, the commit point) and record. The Init's `op`
//! lives in the project's record, not the Store's: the Store's `last_op`
//! stays clear, and a settled Init leaves the project's record whole
//! (after) or no record at all (before).
use crate::fixture::{call, noise, spawn_worker, WorkerProc};
use crate::gate::{park, Kill};
use crate::invariants::{
    assert_settled_invariants, branch_heads, DoctorCheck, FileCheck, LeftoverScope, MountCheck,
    SettledExpect,
};
use layerfs_api::home::{paths, read_record};
use layerfs_home::json;
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

const WORKER: &str = "docker";
const TEXT: &str = "project p\n";
const MORE: &str = "project q\n";

/// A home with Store `s` (project `s/p`) on `machine`, and folder `more`
/// (about 12 MB) for the Init of `s/q`.
struct Home {
    home: PathBuf,
    scratch: PathBuf,
    worker: Option<WorkerProc>,
    heads: Vec<(String, String)>,
    more: PathBuf,
    machine: &'static str,
}

impl Drop for Home {
    fn drop(&mut self) {
        crate::common::remove_home(&self.home);
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

fn home(tag: &str, machine: &'static str) -> Home {
    let home = crate::common::tempdir(&format!("stage-init-{tag}-home"));
    let scratch = crate::common::tempdir(&format!("stage-init-{tag}-scratch"));
    let src = scratch.join("src");
    let more = scratch.join("more");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&more).unwrap();
    std::fs::write(src.join("a.txt"), TEXT).unwrap();
    std::fs::write(more.join("b.txt"), MORE).unwrap();
    std::fs::write(more.join("big.bin"), noise(12 << 20)).unwrap();
    call(&home, &["home", "init"]);
    let worker = (machine == WORKER).then(|| spawn_worker(&scratch, &home, WORKER));
    call(&home, &["store", "create", "s", "--machine", machine]);
    call(&home, &["project", "init", "s/p", src.to_str().unwrap()]);
    let heads = branch_heads(&home, "s/p");
    Home {
        home,
        scratch,
        worker,
        heads,
        more,
        machine,
    }
}

/// What a cooperative stop at a point answers.
#[derive(Clone, Copy, Debug)]
enum Coop {
    /// `Stopped` in one of these phases, before the commit point.
    Stopped(&'static [&'static str]),
    /// The Init is past its commit point and finishes: success, or
    /// `Stopped` saying `committed: true`.
    Finishes,
}

/// Store `s`'s invariants (I1, its `last_op` untouched by an Init, and
/// with `leftovers`, I5) with project `s/p` readable.
fn store_settled<'a>(h: &'a Home, leftovers: Option<LeftoverScope<'a>>) -> SettledExpect<'a> {
    let mount = if h.machine == HOST_MACHINE {
        MountCheck::Host {
            project: "s/p",
            from_branch: "main",
            verify_path: Some("/a.txt"),
            verify_text: Some(TEXT),
        }
    } else {
        MountCheck::NotApplicable("Store is on worker docker")
    };
    SettledExpect {
        call: "project.init",
        phase: None,
        committed: false,
        machine: Some(h.machine),
        retired: None,
        format_status: None,
        branch_heads: Some(("s/p", &h.heads)),
        file: Some(FileCheck::Read {
            project: "s/p",
            branch: "main",
            path: "/a.txt",
            expected_text: Some(TEXT),
        }),
        mount,
        leftovers,
    }
}

/// `file read s/q main /b.txt`: its text, or the refusal's code.
fn read_q(home: &Path) -> Result<String, String> {
    let out = crate::common::run(&mut crate::common::layerfs(
        home,
        &["file", "read", "s/q", "main", "/b.txt", "--json"],
    ));
    let said = crate::common::text(&out.stdout);
    let value = json::parse(said.trim()).unwrap_or_default();
    if out.status.success() {
        Ok(value.get_text("text").unwrap_or_default().to_owned())
    } else {
        let refused = crate::common::text(&out.stderr);
        let refused = refused.lines().last().unwrap_or_default();
        let refused = json::parse(refused).unwrap_or_default();
        Err(refused.get_text("error").unwrap_or_default().to_owned())
    }
}

/// Any `incoming/init-*` copy left under `root`.
fn init_copies(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("init-") && dir.ends_with("incoming") {
                found.push(path);
            } else if depth < 4 && entry.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push((path, depth + 1));
            }
        }
    }
    found
}

/// One case: `project init s/q` parked at `point` and stopped by `how`.
/// A `SIGKILL` leaves `s/q` before the commit point unless `committed`;
/// the record's `op` names `phase` until a call settles it.
fn case(machine: &'static str, point: &str, phase: &str, committed: bool, coop: Coop, how: Kill) {
    let tag = format!("{machine}-{point}-{how:?}").to_lowercase();
    let h = home(&tag, machine);
    let words = ["project", "init", "s/q", h.more.to_str().unwrap()];
    let parked = park(&h.home, &words, "project.init", point);
    let mut committed = committed;
    let record = paths::project_record(&h.home, "s", "q");
    match parked.stop(how) {
        None => {
            // I3: the dead Init's `op` names the stage it was in
            let rec = read_record(&record).unwrap();
            if let Some(rec) = rec.as_ref().filter(|_| point != "AfterRecord") {
                let op = rec.get("op").unwrap_or_else(|| panic!("{point}: {rec:?}"));
                assert_eq!(op.get_text("name"), Some("project.init"), "{rec:?}");
                assert_eq!(op.get_text("phase"), Some(phase), "{rec:?}");
                if machine == HOST_MACHINE && phase == "install" {
                    assert!(rec.get_text("stack").is_some(), "{rec:?}");
                    assert!(rec.get("manifest").is_none(), "{rec:?}");
                    assert!(rec.get("installed").is_none(), "{rec:?}");
                }
            }
        }
        Some(ended) => {
            let code = ended.status.code();
            let refusal = ended.refusal();
            match coop {
                Coop::Stopped(phases) => {
                    // I7
                    assert_eq!(code, Some(130), "{point}: {ended:?}");
                    let refusal = refusal.unwrap_or_else(|| panic!("{point}: {ended:?}"));
                    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
                    let detail = refusal.get("detail").cloned().unwrap_or_default();
                    let said = detail.get_text("phase").unwrap_or_default();
                    assert!(phases.contains(&said), "{point}: {refusal:?}");
                    assert_eq!(detail.get("committed"), Some(&SdkValue::Bool(false)));
                    assert_eq!(detail.get_text("where"), Some(machine), "{refusal:?}");
                    committed = false;
                }
                Coop::Finishes => {
                    if code != Some(0) {
                        assert_eq!(code, Some(130), "{point}: {ended:?}");
                        let refusal = refusal.unwrap_or_else(|| panic!("{point}: {ended:?}"));
                        assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
                        let detail = refusal.get("detail").cloned().unwrap_or_default();
                        assert_eq!(detail.get("committed"), Some(&SdkValue::Bool(true)));
                        assert_eq!(detail.get_text("where"), Some(machine), "{refusal:?}");
                    }
                    committed = true;
                }
            }
        }
    }
    // I1: Store `s` and project `s/p` stay usable
    assert_settled_invariants(&h.home, "s", &store_settled(&h, None));
    // I2: `s/q` holds its folder after the commit point, and is absent before
    match read_q(&h.home) {
        Ok(text) => {
            assert!(committed, "{point}: s/q is readable before its install");
            assert_eq!(text, MORE);
        }
        Err(code) => {
            assert!(!committed, "{point}: s/q refused {code} after its install");
            assert_eq!(code, "NotFound", "{point}");
        }
    }
    // I4: the Init again settles the stopped one and works, or answers
    // what is already there; the record keeps no `op`
    let again = call(&h.home, &words);
    assert!(again.get("commit").is_some(), "{again:?}");
    assert_eq!(read_q(&h.home).as_deref(), Ok(MORE));
    let rec = read_record(&record).unwrap().expect("s/q's record");
    assert_eq!(rec.get("op"), None, "{point}: {rec:?}");
    // I5: the next maintenance call leaves nothing, no worker copy included
    call(&h.home, &["store", "compact", "s"]);
    let clean = LeftoverScope {
        other_root: h.worker.as_ref().map(|w| w.root.as_path()),
        doctor: if machine == HOST_MACHINE {
            DoctorCheck::All
        } else {
            DoctorCheck::None
        },
    };
    assert_settled_invariants(&h.home, "s", &store_settled(&h, Some(clean)));
    if let Some(worker) = &h.worker {
        assert_eq!(init_copies(&worker.root), Vec::<PathBuf>::new(), "{point}");
    }
    assert_eq!(init_copies(&h.home), Vec::<PathBuf>::new(), "{point}");
}

macro_rules! kind {
    (sigkill) => {
        Kill::Sigkill
    };
    (sigint) => {
        Kill::Sigint
    };
}

macro_rules! cases {
    ($($name:ident: $machine:expr, $point:literal, $phase:literal, $committed:literal, $coop:expr => $($kind:ident)+;)*) => {
        $(
            mod $name {
                use super::*;
                $(
                    #[test]
                    fn $kind() {
                        case($machine, $point, $phase, $committed, $coop, kind!($kind));
                    }
                )+
            }
        )*
    };
}

const HOST: &str = HOST_MACHINE;

cases! {
    init_host_after_check: HOST, "AfterCheck", "check", false, Coop::Stopped(&["check"]) => sigkill sigint;
    init_host_before_install: HOST, "BeforeInstall", "install", false, Coop::Stopped(&["install"]) => sigkill sigint;
    init_host_after_install: HOST, "AfterInstall", "install", true, Coop::Finishes => sigkill sigint;
    init_host_publishing: HOST, "Publishing", "install", true, Coop::Finishes => sigkill;
    init_host_after_record: HOST, "AfterRecord", "record", true, Coop::Finishes => sigkill sigint;
    init_worker_after_check: WORKER, "AfterCheck", "check", false, Coop::Stopped(&["check"]) => sigkill sigint;
    init_worker_during_send: WORKER, "DuringSend", "send", false, Coop::Stopped(&["send"]) => sigkill sigint;
    init_worker_after_send: WORKER, "AfterSend", "send", false, Coop::Stopped(&["send"]) => sigkill sigint;
    init_worker_before_install: WORKER, "BeforeInstall", "install", false, Coop::Stopped(&["install"]) => sigkill sigint;
    init_worker_after_install: WORKER, "AfterInstall", "install", true, Coop::Finishes => sigkill sigint;
    init_worker_publishing: WORKER, "Publishing", "install", true, Coop::Finishes => sigkill;
    init_worker_after_record: WORKER, "AfterRecord", "record", true, Coop::Finishes => sigkill sigint;
}

#[test]
fn published_answer_survives_a_later_index_failure() {
    for machine in [HOST, WORKER] {
        let h = home("published-answer", machine);
        let words = ["project", "init", "s/q", h.more.to_str().unwrap()];
        let mut parked = park(&h.home, &words, "project.init", "AfterRecord");
        let path = paths::project_record(&h.home, "s", "q");
        let saved = std::fs::read(&path).unwrap();
        let record = read_record(&path).unwrap().unwrap();
        assert!(record.get("op").is_none());
        let created = layerfs_home::reply::time::iso(record.get_int("created").unwrap());
        std::fs::write(&path, b"unreadable index").unwrap();
        parked.go();
        let ended = parked.ended();
        std::fs::write(&path, saved).unwrap();
        assert!(ended.status.success(), "{ended:?}");
        let reply = json::parse(ended.stdout.trim()).unwrap();
        assert_eq!(reply.get_text("created_at"), Some(created.as_str()));
        let again = call(&h.home, &words);
        assert_eq!(reply.get_text("commit"), again.get_text("commit"));
        assert_eq!(read_q(&h.home).as_deref(), Ok(MORE));
    }
}

#[test]
fn independent_worker_imports_overlap_while_an_existing_project_stays_writable() {
    let h = home("overlap", WORKER);
    let src = h.more.to_str().unwrap();
    let start = |name: &str| {
        park(
            &h.home,
            &["project", "init", name, src],
            "project.init",
            "DuringSend",
        )
    };
    let mut one = start("s/q");
    let mut two = start("s/r");
    let fork = call(&h.home, &["branch", "fork", "s/p", "concurrent", "main"]);
    assert!(fork.get_text("commit").is_some());
    assert!(!one.gone() && !two.gone());
    two.go();
    let ended = two.ended();
    assert!(ended.status.success(), "{ended:?}");
    let read = call(&h.home, &["file", "read", "s/r", "main", "/b.txt"]);
    assert_eq!(read.get_text("text"), Some(MORE));
    assert!(!one.gone());
    one.go();
    let ended = one.ended();
    assert!(ended.status.success(), "{ended:?}");
    assert_eq!(read_q(&h.home).as_deref(), Ok(MORE));
}

/// A stopped Init whose entry cannot be settled (its record cannot be
/// read, so its `op` cannot be marked uncertain) still answers its own
/// `Stopped`. The record is made unreadable while the Init is parked at
/// `AfterCheck`, where a stop returns before anything reads it again, so
/// only the settle meets the unreadable record. It answers `Stopped`, with the settle's failure beside it in `detail.settle`: the
/// settle's failure never replaces the Init's outcome (stopfix v1 item 1).
#[test]
fn a_settle_that_fails_keeps_the_inits_own_answer() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        crate::invariants::not_run("a read-only folder does not stop uid 0");
        return;
    }
    let h = home("settle-fails", HOST);
    let words = ["project", "init", "s/q", h.more.to_str().unwrap()];
    let parked = park(&h.home, &words, "project.init", "AfterCheck");
    let record = paths::project_record(&h.home, "s", "q");
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
    let ended = parked.stop(Kill::Sigint);
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ended = ended.expect("a SIGINT answers");
    assert_eq!(ended.status.code(), Some(130), "{ended:?}");
    let refusal = ended.refusal().unwrap_or_else(|| panic!("{ended:?}"));
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    let detail = refusal.get("detail").cloned().unwrap_or_default();
    assert_eq!(detail.get_text("phase"), Some("check"), "{refusal:?}");
    assert_eq!(detail.get("committed"), Some(&SdkValue::Bool(false)));
    let settle = detail
        .get("settle")
        .unwrap_or_else(|| panic!("the settle's failure is not reported: {refusal:?}"));
    assert!(settle.get_text("message").is_some(), "{refusal:?}");
    // the entry kept its `op`: the Init again settles it and works
    let rec = read_record(&record).unwrap().expect("s/q's entry stays");
    assert!(rec.get("op").is_some(), "{rec:?}");
    let again = call(&h.home, &words);
    assert!(again.get("commit").is_some(), "{again:?}");
    assert_eq!(read_q(&h.home).as_deref(), Ok(MORE));
}

/// Which record a stopped worker Init cannot read once its worker is gone.
#[derive(Clone, Copy, Debug)]
enum Unreadable {
    /// Store `s`'s record: the copy's `init_staged` record cannot be
    /// written, so the entry's `op` is made uncertain instead.
    Store,
    /// Project `s/q`'s record: the entry cannot be read to record the copy.
    Project,
}

/// A worker Init stopped at `point`, after its copy was sent and before its
/// Init request, whose copy's discard is not confirmed (its worker is gone)
/// and whose copy cannot be recorded `init_staged` (`unreadable`), still
/// answers its own `Stopped { phase, committed: false, where }` (130), the
/// record's failure beside it once, in the message and in `detail.settle`
/// (layerfs-project#373 B7; before, the record's failure replaced it). The
/// entry stays with its `op`, which names the copy, so the Init run again
/// (its worker back) settles it, and `store compact` leaves no copy.
fn unrecorded_discard(point: &str, phase: &str, unreadable: Unreadable) {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        crate::invariants::not_run("an unreadable record does not stop uid 0");
        return;
    }
    let tag = format!("unrecorded-{point}-{unreadable:?}").to_lowercase();
    let mut h = home(&tag, WORKER);
    let words = ["project", "init", "s/q", h.more.to_str().unwrap()];
    let parked = park(&h.home, &words, "project.init", point);
    // the worker is gone: the stop's discard of the copy is not confirmed
    drop(h.worker.take());
    let record = paths::project_record(&h.home, "s", "q");
    let blocked = match unreadable {
        Unreadable::Store => paths::store_record(&h.home, "s"),
        Unreadable::Project => record.clone(),
    };
    let mode = std::fs::metadata(&blocked).unwrap().permissions().mode();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let ended = parked.stop(Kill::Sigint);
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(mode)).unwrap();
    let ended = ended.expect("a SIGINT answers");
    assert_eq!(ended.status.code(), Some(130), "{ended:?}");
    let refusal = ended.refusal().unwrap_or_else(|| panic!("{ended:?}"));
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    let detail = refusal.get("detail").cloned().unwrap_or_default();
    assert_eq!(detail.get_text("phase"), Some(phase), "{refusal:?}");
    assert_eq!(detail.get("committed"), Some(&SdkValue::Bool(false)));
    assert_eq!(detail.get_text("where"), Some(WORKER), "{refusal:?}");
    let settle = detail
        .get("settle")
        .unwrap_or_else(|| panic!("the record's failure is not reported: {refusal:?}"));
    assert!(settle.get_text("message").is_some(), "{refusal:?}");
    let message = refusal.get_text("message").unwrap_or_default();
    assert_eq!(
        message.matches("settling its entry failed too").count(),
        1,
        "{refusal:?}"
    );
    // the entry stays, its `op` naming the copy for the call that settles it
    let rec = read_record(&record).unwrap().expect("s/q's entry stays");
    let op = rec.get("op").unwrap_or_else(|| panic!("{rec:?}"));
    let args = op.get("args").cloned().unwrap_or_default();
    assert!(args.get_text("copy").is_some(), "{rec:?}");
    // its worker back, the Init again settles the entry and works
    h.worker = Some(spawn_worker(&h.scratch, &h.home, WORKER));
    let again = call(&h.home, &words);
    assert!(again.get("commit").is_some(), "{again:?}");
    assert_eq!(read_q(&h.home).as_deref(), Ok(MORE));
    let rec = read_record(&record).unwrap().expect("s/q's record");
    assert_eq!(rec.get("op"), None, "{rec:?}");
    // the next maintenance call leaves no copy on the worker
    call(&h.home, &["store", "compact", "s"]);
    let root = h.worker.as_ref().map(|w| w.root.clone()).unwrap();
    assert_eq!(init_copies(&root), Vec::<PathBuf>::new(), "{point}");
}

#[test]
fn init_worker_after_send_unrecorded_copy_answers_stopped() {
    unrecorded_discard("AfterSend", "send", Unreadable::Store);
}

#[test]
fn init_worker_before_install_unrecorded_copy_answers_stopped() {
    unrecorded_discard("BeforeInstall", "install", Unreadable::Store);
}

#[test]
fn init_worker_after_send_unreadable_entry_answers_stopped() {
    unrecorded_discard("AfterSend", "send", Unreadable::Project);
}
