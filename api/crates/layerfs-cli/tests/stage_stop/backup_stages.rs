//! `backup.create` (a Store on this host, and one on the worker) and
//! `backup.restore` (into a new Store, and over the Store it came from),
//! stopped at each stage boundary. They need the `LAYERFS_REMOTE_*`
//! variables `layerfs-store`'s `tests/minio_service.sh` prints; without
//! them each case says NOT_RUN and passes. A restore installs as the
//! daemons' user: on Linux its cases need uid 0, and say NOT_RUN without.
//! Each NOT_RUN line goes past the harness ([`not_run`]), so a run shows
//! every case that did not run.
use crate::common::{layerfs, run_with_stdin, tempdir, text};
use crate::fixture::{call, noise, spawn_worker, WorkerProc};
use crate::gate::{park, Ended, Kill};
use crate::invariants::{
    assert_settled_invariants, branch_heads, not_run, DoctorCheck, FileCheck, LeftoverScope,
    MountCheck, SettledExpect,
};
use layerfs_home::disk::paths;
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

const WORKER: &str = "docker";
const TEXT: &str = "the backed up bytes\n";

/// The bucket's connection, from the environment.
struct Remote {
    endpoint: String,
    bucket: String,
    access: String,
    secret: String,
}

fn remote() -> Option<Remote> {
    let var = |name| std::env::var(name).ok();
    let found = Remote {
        endpoint: var("LAYERFS_REMOTE_ENDPOINT")?,
        bucket: var("LAYERFS_REMOTE_BUCKET")?,
        access: var("LAYERFS_REMOTE_ACCESS_KEY")?,
        secret: var("LAYERFS_REMOTE_SECRET_KEY")?,
    };
    Some(found)
}

/// A home with Store `s` (project `s/p`, about 12 MB) on `machine` and
/// bucket `b` connected under a prefix of its own.
struct Home {
    home: PathBuf,
    scratch: PathBuf,
    worker: Option<WorkerProc>,
    heads: Vec<(String, String)>,
    machine: &'static str,
}

impl Drop for Home {
    fn drop(&mut self) {
        crate::common::remove_home(&self.home);
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

fn home(remote: &Remote, tag: &str, machine: &'static str) -> Home {
    let home = tempdir(&format!("stage-bk-{tag}-home"));
    let scratch = tempdir(&format!("stage-bk-{tag}-scratch"));
    let src = scratch.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), TEXT).unwrap();
    std::fs::write(src.join("big.bin"), noise(12 << 20)).unwrap();
    call(&home, &["home", "init"]);
    let worker = (machine == WORKER).then(|| spawn_worker(&scratch, &home, WORKER));
    call(&home, &["store", "create", "s", "--machine", machine]);
    // a prefix of its own per run: a container's test process may reuse a pid
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let url = format!(
        "{}/{}/e1-{tag}-{}-{run}",
        remote.endpoint,
        remote.bucket,
        std::process::id()
    );
    let words = [
        "backup",
        "connect",
        "b",
        &url,
        "--access-key",
        &remote.access,
        "--key-stdin",
    ];
    let connected = run_with_stdin(&mut layerfs(&home, &words), remote.secret.as_bytes());
    assert!(connected.status.success(), "{}", text(&connected.stderr));
    call(&home, &["project", "init", "s/p", src.to_str().unwrap()]);
    let heads = branch_heads(&home, "s/p");
    Home {
        home,
        scratch,
        worker,
        heads,
        machine,
    }
}

/// The sha256 of the bucket's copy of file `s`, as `backup list` reads it.
fn listed_sha256(home: &Path) -> Option<String> {
    let listed = call(home, &["backup", "list", "--bucket", "b", "--detail"]);
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("backup list: {listed:?}");
    };
    items
        .iter()
        .find(|item| item.get_text("file") == Some("s"))
        .and_then(|item| item.get_text("sha256").map(str::to_owned))
}

fn expect<'a>(
    h: &'a Home,
    project: &'a str,
    phase: Option<&'a str>,
    committed: bool,
    leftovers: Option<LeftoverScope<'a>>,
) -> SettledExpect<'a> {
    let mount = if h.machine == HOST_MACHINE {
        MountCheck::Host {
            project,
            from_branch: "main",
            verify_path: Some("/a.txt"),
            verify_text: Some(TEXT),
        }
    } else {
        MountCheck::NotApplicable("Store is on worker docker")
    };
    SettledExpect {
        call: "backup.create",
        phase,
        committed,
        machine: Some(h.machine),
        retired: None,
        format_status: None,
        branch_heads: Some((project, &h.heads)),
        file: Some(FileCheck::Read {
            project,
            branch: "main",
            path: "/a.txt",
            expected_text: Some(TEXT),
        }),
        mount,
        leftovers,
    }
}

/// The phase a cooperative stop answered, checked against what the case
/// allows (I7): `Stopped`, exit 130, one of `phases`, `committed` as
/// `committed` says when it says, and `where`. Returns the phase and the
/// commit.
fn answered(
    ended: &Ended,
    point: &str,
    phases: &[&str],
    committed: Option<bool>,
    at: &str,
) -> (String, bool) {
    assert_eq!(ended.status.code(), Some(130), "{point}: {ended:?}");
    let refusal = ended
        .refusal()
        .unwrap_or_else(|| panic!("{point}: no refusal: {ended:?}"));
    assert_eq!(refusal.get_text("error"), Some("Stopped"), "{refusal:?}");
    let detail = refusal.get("detail").cloned().unwrap_or_default();
    let said = detail.get_text("phase").unwrap_or_default().to_owned();
    assert!(phases.contains(&said.as_str()), "{point}: {refusal:?}");
    let Some(SdkValue::Bool(done)) = detail.get("committed").cloned() else {
        panic!("{point}: no committed: {refusal:?}");
    };
    if let Some(want) = committed {
        assert_eq!(done, want, "{point}: {refusal:?}");
    }
    assert_eq!(detail.get_text("where"), Some(at), "{refusal:?}");
    (said, done)
}

/// One `backup.create` case: the Store changed since its first backup, the
/// create parked at `point` and stopped by `how`.
fn create_case(
    machine: &'static str,
    point: &str,
    phase: &str,
    coop: &[&str],
    committed: bool,
    how: Kill,
) {
    let Some(remote) = remote() else {
        not_run("LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    let tag = format!("c-{machine}-{point}-{how:?}").to_lowercase();
    let h = home(&remote, &tag, machine);
    let first = call(&h.home, &["backup", "create", "s", "b", "--detail"]);
    let first = first.get_text("sha256").expect("sha256").to_owned();
    // the Store changes, so the next snapshot is another copy
    let more = h.scratch.join("more");
    std::fs::create_dir_all(&more).unwrap();
    std::fs::write(more.join("b.txt"), b"more\n").unwrap();
    call(&h.home, &["project", "init", "s/q", more.to_str().unwrap()]);
    let parked = park(
        &h.home,
        &["backup", "create", "s", "b"],
        "backup.create",
        point,
    );
    let mut landed = (phase.to_owned(), committed);
    if let Some(ended) = parked.stop(how) {
        landed = answered(&ended, point, coop, Some(committed), machine);
    }
    let (landed, committed) = landed;
    // I2: the bucket holds the first copy before the commit point, the new
    // one after it
    let now = listed_sha256(&h.home);
    assert_eq!(
        now.as_deref() == Some(first.as_str()),
        !committed,
        "{now:?}"
    );
    // I1–I3
    let settled = expect(&h, "s/p", Some(&landed), committed, None);
    assert_settled_invariants(&h.home, "s", &settled);
    // I4: the create again uploads the Store's copy
    let again = call(&h.home, &["backup", "create", "s", "b", "--detail"]);
    assert_eq!(again.get_text("outcome"), Some("created"), "{again:?}");
    assert_eq!(listed_sha256(&h.home).as_deref(), again.get_text("sha256"));
    // I5: the next maintenance call leaves nothing
    call(&h.home, &["store", "compact", "s"]);
    let clean = LeftoverScope {
        other_root: h.worker.as_ref().map(|w| w.root.as_path()),
        doctor: if machine == HOST_MACHINE {
            DoctorCheck::All
        } else {
            DoctorCheck::None
        },
    };
    let settled = expect(&h, "s/p", None, true, Some(clean));
    assert_settled_invariants(&h.home, "s", &settled);
}

/// Into a new Store `fresh`, or over Store `s` itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Into {
    New,
    Over,
}

/// One `backup.restore` case: the restore parked at `point` and stopped by
/// `how`. A `SIGKILL` there leaves the Store before the commit point unless
/// `committed`. A replacement settles at `phase`. A new Store publishes its
/// final link with its first record. A `SIGINT` answers one of `coop`, its commit as
/// `coop_committed` says when it says.
#[allow(clippy::too_many_arguments)]
fn restore_case(
    into: Into,
    point: &str,
    phase: &str,
    committed: bool,
    coop: &[&str],
    coop_committed: Option<bool>,
    how: Kill,
) {
    let Some(remote) = remote() else {
        not_run("LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    if layerfs_home::lock::flock::euid() != 0 {
        not_run("backup.restore installs as uid 0 on Linux (run as root)");
        return;
    }
    let tag = format!("r-{into:?}-{point}-{how:?}").to_lowercase();
    let h = home(&remote, &tag, HOST_MACHINE);
    call(&h.home, &["backup", "create", "s", "b"]);
    let target = match into {
        Into::New => "fresh",
        Into::Over => "s",
    };
    let project = format!("{target}/p");
    let words = ["backup", "restore", "b", "s", target];
    let parked = park(&h.home, &words, "backup.restore", point);
    let mut landed = (phase.to_owned(), committed);
    if let Some(ended) = parked.stop(how) {
        landed = answered(&ended, point, coop, coop_committed, HOST_MACHINE);
    }
    let (landed, committed) = landed;
    fn restored<'a>(
        h: &'a Home,
        project: &'a str,
        phase: Option<&'a str>,
        leftovers: Option<LeftoverScope<'a>>,
    ) -> SettledExpect<'a> {
        SettledExpect {
            call: "backup.restore",
            ..expect(h, project, phase, true, leftovers)
        }
    }
    if into == Into::New && !committed {
        // I2: no Store `fresh` at all before its install
        assert!(!paths::store_file(&h.home, "fresh").exists(), "{point}");
        assert!(!paths::store_record(&h.home, "fresh").exists(), "{point}");
    } else {
        // I1–I3: the Store is usable, on the side the commit says
        let phase = if into == Into::New {
            let record = layerfs_api::home::read_record(&paths::store_record(&h.home, target))
                .unwrap()
                .unwrap();
            assert!(record.get("op").is_none(), "{record:?}");
            let link = record.get("backups").unwrap().get("b").unwrap();
            assert_eq!(link.get_text("file"), Some("s"));
            None
        } else {
            Some(landed.as_str())
        };
        let mut settled = restored(&h, &project, phase, None);
        settled.committed = committed;
        assert_settled_invariants(&h.home, target, &settled);
    }
    // I4: the restore again works
    let again = call(
        &h.home,
        &["backup", "restore", "b", "s", target, "--detail"],
    );
    assert!(
        matches!(again.get_text("outcome"), Some("created" | "replaced")),
        "{again:?}"
    );
    // I5: the next maintenance call leaves nothing (the restore's staging
    // folders included)
    call(&h.home, &["store", "compact", target]);
    let clean = LeftoverScope {
        other_root: None,
        doctor: DoctorCheck::All,
    };
    assert_settled_invariants(&h.home, target, &restored(&h, &project, None, Some(clean)));
}

/// A new-Store restore killed between its project records and its Store
/// record (B10 writes the project records first) leaves `store/fresh/`
/// with project records, the Store file linked from the restore's folder,
/// and no Store record. A later `store create fresh`, straight away or
/// after another restore swept the killed one's folder, makes an empty
/// Store: it never takes those project records over (stopfix v1 item 4).
fn orphan_case(then_restore: bool) {
    let Some(remote) = remote() else {
        not_run("LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    if layerfs_home::lock::flock::euid() != 0 {
        not_run("backup.restore installs as uid 0 on Linux (run as root)");
        return;
    }
    let tag = format!("orphan-{then_restore}");
    let h = home(&remote, &tag, HOST_MACHINE);
    call(&h.home, &["backup", "create", "s", "b"]);
    let words = ["backup", "restore", "b", "s", "fresh"];
    park(&h.home, &words, "backup.restore", "AfterProjects").sigkill();
    // the window B10 opens: project records and no Store record
    let projects = paths::store_dir(&h.home, "fresh").join("project");
    assert!(projects.join("p").exists(), "{}", projects.display());
    assert!(!paths::store_record(&h.home, "fresh").exists());
    if then_restore {
        // another restore sweeps the killed one's folder
        let other = call(
            &h.home,
            &["backup", "restore", "b", "s", "other", "--detail"],
        );
        assert_eq!(other.get_text("outcome"), Some("created"), "{other:?}");
    }
    call(&h.home, &["store", "create", "fresh"]);
    let listed = call(&h.home, &["project", "list", "--store", "fresh"]);
    assert_eq!(
        listed.get("items"),
        Some(&SdkValue::List(Vec::new())),
        "the new Store took the killed restore's project records over"
    );
    // `project list` reads the Store, so it is empty either way: the
    // records folder is where a left record would be taken over
    assert!(
        !projects.join("p").exists(),
        "the new Store keeps the killed restore's project record {}",
        projects.join("p").display()
    );
    // and the name is free: an Init of `p` in the new Store works
    let src = h.scratch.join(format!("{tag}-src"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), "x").unwrap();
    call(
        &h.home,
        &["project", "init", "fresh/p", src.to_str().unwrap()],
    );
}

#[test]
fn a_killed_new_restores_projects_are_not_adopted_by_store_create() {
    orphan_case(false);
}

#[test]
fn a_killed_new_restores_projects_are_not_adopted_after_a_sweep() {
    orphan_case(true);
}

macro_rules! kind {
    (sigkill) => {
        Kill::Sigkill
    };
    (sigint) => {
        Kill::Sigint
    };
}

macro_rules! create_cases {
    ($($name:ident: $machine:expr, $point:literal, $phase:literal, $coop:expr, $committed:literal => $($kind:ident)+;)*) => {
        $(
            mod $name {
                use super::*;
                $(
                    #[test]
                    fn $kind() {
                        create_case($machine, $point, $phase, $coop, $committed, kind!($kind));
                    }
                )+
            }
        )*
    };
}

macro_rules! restore_cases {
    ($($name:ident: $into:ident, $point:literal, $phase:literal, $committed:literal, $coop:expr, $coop_committed:expr => $($kind:ident)+;)*) => {
        $(
            mod $name {
                use super::*;
                $(
                    #[test]
                    fn $kind() {
                        restore_case(Into::$into, $point, $phase, $committed, $coop, $coop_committed, kind!($kind));
                    }
                )+
            }
        )*
    };
}

const HOST: &str = HOST_MACHINE;

#[test]
fn failed_new_restore_keeps_the_link_until_the_next_sweep() {
    use std::os::unix::fs::MetadataExt;

    let Some(remote) = remote() else { return };
    if layerfs_home::lock::flock::euid() != 0 {
        not_run("backup.restore requires uid 0");
        return;
    }
    let h = home(&remote, "restore-rollback", HOST_MACHINE);
    call(&h.home, &["backup", "create", "s", "b"]);
    let words = ["backup", "restore", "b", "s", "fresh"];
    let mut parked = park(&h.home, &words, "backup.restore", "AfterProjects");
    // Refuse publication and prevent rollback from proving the name is free.
    let record = paths::store_record(&h.home, "fresh");
    std::fs::create_dir(&record).unwrap();
    parked.go();
    let ended = parked.ended();
    assert!(ended.stderr.contains("cleaning up failed too"), "{ended:?}");
    let store = paths::store_file(&h.home, "fresh");
    let linked = std::fs::metadata(&store).unwrap();
    assert_eq!(linked.nlink(), 2);
    let witness = std::fs::read_dir(h.home.join("store"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".restore-")
        })
        .unwrap();
    let staged = std::fs::metadata(witness.join("store.sqlite")).unwrap();
    assert_eq!((linked.dev(), linked.ino()), (staged.dev(), staged.ino()));
    // An unrelated restore sweeps ended folders. Neither a directory
    // nor an unreadable record proves that this one was published.
    call(&h.home, &["backup", "restore", "b", "s", "other"]);
    assert!(witness.exists());
    std::fs::remove_dir(&record).unwrap();
    std::fs::write(&record, b"{").unwrap();
    call(&h.home, &["backup", "restore", "b", "s", "third"]);
    assert!(witness.exists());
    assert_eq!(std::fs::read(&record).unwrap(), b"{");
    assert_eq!(std::fs::metadata(&store).unwrap().nlink(), 2);
    std::fs::remove_file(record).unwrap();
    call(&h.home, &words);
    assert!(!witness.exists());
    assert_eq!(std::fs::metadata(store).unwrap().nlink(), 1);
    assert_eq!(branch_heads(&h.home, "fresh/p"), h.heads);
}

#[test]
fn new_restore_does_not_take_an_unrecorded_project_folder() {
    let Some(remote) = remote() else { return };
    if layerfs_home::lock::flock::euid() != 0 {
        not_run("backup.restore requires uid 0");
        return;
    }
    let h = home(&remote, "foreign-project", HOST_MACHINE);
    call(&h.home, &["backup", "create", "s", "b"]);
    let words = ["backup", "restore", "b", "s", "fresh"];
    let mut parked = park(&h.home, &words, "backup.restore", "BeforeInstall");
    let project = paths::store_dir(&h.home, "fresh").join("project/unrelated");
    layerfs_home::disk::private_dir(&paths::store_dir(&h.home, "fresh")).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let marker = project.join("record.json");
    std::fs::write(&marker, b"preserve me").unwrap();
    parked.go();
    let ended = parked.ended();
    assert_eq!(
        ended.refusal().as_ref().and_then(|v| v.get_text("error")),
        Some("Exists"),
        "{ended:?}"
    );
    assert!(!paths::store_file(&h.home, "fresh").exists());
    assert!(!paths::store_record(&h.home, "fresh").exists());
    assert_eq!(std::fs::read(marker).unwrap(), b"preserve me");
}

#[test]
fn replacement_refuses_an_unrelated_database_with_the_same_empty_heads() {
    let Some(remote) = remote() else { return };
    if layerfs_home::lock::flock::euid() != 0 {
        not_run("backup.restore requires uid 0");
        return;
    }
    let h = home(&remote, "foreign-db", HOST_MACHINE);
    call(&h.home, &["store", "create", "empty"]);
    call(&h.home, &["store", "create", "other"]);
    call(&h.home, &["backup", "create", "empty", "b"]);
    let words = ["backup", "restore", "b", "empty", "empty"];
    let mut parked = park(&h.home, &words, "backup.restore", "BeforeInstall");
    let destination = paths::store_file(&h.home, "empty");
    let other = paths::store_file(&h.home, "other");
    let bytes = std::fs::read(&other).unwrap();
    std::fs::rename(&other, &destination).unwrap();
    parked.go();
    let ended = parked.ended();
    assert_eq!(
        ended.refusal().as_ref().and_then(|v| v.get_text("error")),
        Some("Conflict"),
        "{ended:?}"
    );
    assert_eq!(std::fs::read(destination).unwrap(), bytes);
}

#[test]
fn restore_cannot_replace_a_store_created_during_download() {
    let Some(remote) = remote() else { return };
    if layerfs_home::lock::flock::euid() != 0 {
        not_run("backup.restore requires uid 0");
        return;
    }
    let h = home(&remote, "late-destination", HOST_MACHINE);
    call(&h.home, &["backup", "create", "s", "b"]);
    let words = ["backup", "restore", "b", "s", "fresh"];
    let mut parked = park(&h.home, &words, "backup.restore", "AfterCheck");
    call(&h.home, &["store", "create", "fresh"]);
    let path = paths::store_file(&h.home, "fresh");
    let before = std::fs::read(&path).unwrap();
    parked.go();
    let ended = parked.ended();
    assert_eq!(
        ended.refusal().as_ref().and_then(|v| v.get_text("error")),
        Some("Exists"),
        "{ended:?}"
    );
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn an_explicit_retry_after_install_preserves_new_work() {
    let Some(remote) = remote() else { return };
    if layerfs_home::lock::flock::euid() != 0 {
        not_run("backup.restore requires uid 0");
        return;
    }
    let h = home(&remote, "retry-edited", HOST_MACHINE);
    call(&h.home, &["backup", "create", "s", "b"]);
    let words = ["backup", "restore", "b", "s", "fresh"];
    park(&h.home, &words, "backup.restore", "AfterInstall").sigkill();
    assert_eq!(branch_heads(&h.home, "fresh/p"), h.heads);
    call(&h.home, &["branch", "fork", "fresh/p", "later", "main"]);
    let changed = branch_heads(&h.home, "fresh/p");
    assert_ne!(changed, h.heads);
    let result = layerfs(&h.home, &words).output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(text(&result.stderr).contains("Conflict"), "{result:?}");
    assert_eq!(branch_heads(&h.home, "fresh/p"), changed);
}

#[test]
fn a_replaced_store_is_not_sent_under_the_original_binding() {
    let Some(remote) = remote() else {
        not_run("LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    let h = home(&remote, "replacement", HOST);
    let mut parked = park(
        &h.home,
        &["backup", "create", "s", "b"],
        "backup.create",
        "BeforeLease",
    );
    call(&h.home, &["store", "remove", "s"]);
    call(&h.home, &["store", "create", "s"]);
    parked.go();
    let ended = parked.ended();
    assert_eq!(
        ended.refusal().as_ref().and_then(|v| v.get_text("error")),
        Some("Conflict"),
        "{ended:?}"
    );
    assert_eq!(listed_sha256(&h.home), None);
    call(&h.home, &["backup", "create", "s", "b"]);
    assert!(listed_sha256(&h.home).is_some());
}

create_cases! {
    create_host_after_check: HOST, "AfterCheck", "check", &["check", "snapshot"], false => sigkill sigint;
    create_host_after_snapshot: HOST, "AfterSnapshot", "snapshot", &["snapshot", "upload"], false => sigkill sigint;
    create_host_after_hash: HOST, "AfterHash", "snapshot", &["hash"], false => sigkill sigint;
    create_host_after_announce: HOST, "AfterAnnounce", "upload", &["upload"], false => sigkill sigint;
    create_host_after_upload: HOST, "AfterUpload", "upload", &["upload"], true => sigkill sigint;
    create_worker_after_check: WORKER, "AfterCheck", "check", &["check", "snapshot"], false => sigkill sigint;
    create_worker_after_snapshot: WORKER, "AfterSnapshot", "snapshot", &["snapshot", "send"], false => sigkill sigint;
    create_worker_during_send: WORKER, "DuringSend", "snapshot", &["send"], false => sigkill sigint;
    create_worker_after_send: WORKER, "AfterSend", "snapshot", &["send", "upload"], false => sigkill sigint;
    create_worker_after_hash: WORKER, "AfterHash", "snapshot", &["hash"], false => sigkill sigint;
    create_worker_after_announce: WORKER, "AfterAnnounce", "upload", &["upload"], false => sigkill sigint;
    create_worker_after_upload: WORKER, "AfterUpload", "upload", &["upload"], true => sigkill sigint;
}

restore_cases! {
    restore_new_after_check: New, "AfterCheck", "check", false, &["check", "download"], Some(false) => sigkill sigint;
    restore_new_after_download: New, "AfterDownload", "download", false, &["download", "verify"], Some(false) => sigkill sigint;
    restore_new_after_verify: New, "AfterVerify", "download", false, &["verify", "install"], Some(false) => sigkill sigint;
    restore_new_before_install: New, "BeforeInstall", "install", false, &["install"], None => sigkill sigint;
    restore_new_after_install: New, "AfterInstall", "install", true, &["install"], Some(true) => sigkill sigint;
    restore_new_after_records: New, "AfterRecords", "install", true, &["install"], Some(true) => sigkill sigint;
    restore_over_after_check: Over, "AfterCheck", "check", false, &["check", "download"], Some(false) => sigkill sigint;
    restore_over_after_download: Over, "AfterDownload", "download", false, &["download", "verify"], Some(false) => sigkill sigint;
    // an overwrite's `op` records no `verify`: its advance to `install` meets
    // the stop and answers the recorded phase, `download`
    restore_over_after_verify: Over, "AfterVerify", "download", false, &["download"], Some(false) => sigkill sigint;
    restore_over_before_install: Over, "BeforeInstall", "install", false, &["install"], None => sigkill sigint;
    restore_over_after_install: Over, "AfterInstall", "install", true, &["install"], Some(true) => sigkill sigint;
    restore_over_after_records: Over, "AfterRecords", "install", true, &["install"], Some(true) => sigkill sigint;
}
