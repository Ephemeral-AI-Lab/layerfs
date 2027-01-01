//! The Linux host's daemon, killed while it waits on its own Workspace
//! mount: no signal ends such a process, and a lazy unmount leaves it
//! waiting. The clearing of the mounts a dead daemon left ends the FUSE
//! connection (`backend/process/linux/mounts.rs`).
//! The helper's `free` stage, which ends what a killed Sandbox left, leaves a
//! mount of the machine alone even where a process of the Sandbox sees it.
//! It needs root, `/dev/fuse` and `fusermount3`; without them it says SKIPPED.
#![cfg(target_os = "linux")]
use crate::stuck_fuse::{control_files, ended, script, waiting, Freed};
use layerfs_home::{
    disk::{self, paths},
    names::HOST_ENVIRONMENT,
};
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::{
    lifecycle::{force_remove::local_host, serve::reclaim_daemon},
    record::{discovery, WorkspaceRecord},
    route::machine::Host,
    Daemon, SANDBOX_MOUNTS,
};
use nix::{
    mount::{umount2, MntFlags},
    sys::signal::{killpg, Signal},
};
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

fn unavailable() -> Option<&'static str> {
    if !nix::unistd::Uid::effective().is_root() {
        return Some("not root");
    }
    if !Path::new("/dev/fuse").exists() {
        return Some("no /dev/fuse");
    }
    let helper = Command::new("fusermount3").arg("-V").output().is_ok();
    (!helper).then_some("no fusermount3")
}

/// The stand-in daemon in a folder of its own, its process group its own as
/// a host daemon's is. Dropped, also half started, it leaves no process, no
/// mount and no folder it made.
struct Stuck {
    directory: PathBuf,
    /// Its mount point.
    at: PathBuf,
    /// The folders above `at` that were not there before, deepest first.
    made: Vec<PathBuf>,
    child: Child,
    freed: Option<Freed>,
}

impl Stuck {
    /// Starts it with its mount at `at`, or in its own folder; the process
    /// that waits on the mount with it.
    fn start(name: &str, at: Option<&Path>) -> (Self, LocalProcess) {
        control_files();
        let name = format!("layerfs-stuck-{name}-{}", std::process::id());
        let directory = std::env::temp_dir().canonicalize().unwrap().join(name);
        fs::create_dir(&directory).unwrap();
        let at = at.map_or(directory.join("workspaces/a"), Path::to_path_buf);
        let made = (at.ancestors().skip(1))
            .take_while(|above| !above.exists())
            .map(Path::to_path_buf)
            .collect();
        let requests = directory.join("requests").display().to_string();
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script(&at.display().to_string(), &requests))
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stuck = Self {
            directory,
            at,
            made,
            child,
            freed: None,
        };
        let mut line = String::new();
        let out = stuck.child.stdout.take().unwrap();
        BufReader::new(out).read_line(&mut line).unwrap();
        assert!(line.starts_with("LAYERFS_DAEMON_LISTEN"), "{line:?}");
        let daemon = LocalProcess::observe(stuck.child.id()).unwrap();
        stuck.freed = Some(Freed::later(daemon, &stuck.at));
        (stuck, waiting(daemon))
    }

    /// Kills it and what it started.
    fn kill(&self) {
        let group = nix::unistd::Pid::from_raw(self.child.id() as i32);
        let _ = killpg(group, Signal::SIGKILL);
    }
}

impl Drop for Stuck {
    fn drop(&mut self) {
        drop(self.freed.take());
        self.kill();
        let _ = self.child.wait();
        let _ = umount2(&self.at, MntFlags::MNT_DETACH);
        let _ = fs::remove_dir(&self.at);
        for above in &self.made {
            let _ = fs::remove_dir(above);
        }
        let _ = fs::remove_dir_all(self.directory.join("home"));
        let _ = fs::remove_file(self.directory.join("requests"));
        let _ = fs::remove_dir(&self.directory);
    }
}

#[test]
fn clearing_a_dead_host_daemons_mounts_ends_what_waits_on_them() {
    if let Some(reason) = unavailable() {
        eprintln!("SKIPPED stuck host daemon: {reason}");
        return;
    }
    let (stuck, waits) = Stuck::start("clear", None);
    stuck.kill();
    assert!(
        !ended(waits, Duration::from_millis(500)),
        "nothing waits on the mount: the test proves nothing"
    );
    let at = stuck.at.clone();
    Daemon::clear_mounts(&[at], stuck.at.parent()).unwrap();
    assert!(
        ended(waits, Duration::from_secs(3)),
        "a killed process still waits"
    );
}

/// A process in a cgroup and a mount namespace of its own, as a stage of a
/// Sandbox is before it has the Sandbox's root: it still sees a copy of the
/// machine's mounts.
struct Early {
    group: PathBuf,
    child: Child,
}

impl Early {
    fn start() -> Self {
        let name = format!("layerfs-stuck-{}", std::process::id());
        let group = Path::new("/sys/fs/cgroup").join(name);
        fs::create_dir(&group).unwrap();
        let mut child = Command::new("unshare")
            .args(["--mount", "/bin/sh", "-c", "echo in; exec /bin/sleep 60"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let out = child.stdout.take().unwrap();
        BufReader::new(out).read_line(&mut line).unwrap();
        fs::write(group.join("cgroup.procs"), child.id().to_string()).unwrap();
        Self { group, child }
    }
}

impl Drop for Early {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir(&self.group);
    }
}

#[test]
fn freeing_a_killed_sandbox_leaves_the_machines_own_mounts_alone() {
    let group = Path::new("/sys/fs/cgroup/cgroup.controllers").exists();
    if let Some(reason) = unavailable().or((!group).then_some("no cgroup v2")) {
        eprintln!("SKIPPED stuck host daemon: {reason}");
        return;
    }
    let home = Path::new(SANDBOX_MOUNTS);
    let at = home.join(format!("machine-{}", std::process::id()));
    let (_stuck, waits) = Stuck::start("machine", Some(&at));
    let early = Early::start();
    let seen = fs::read_to_string(format!("/proc/{}/mountinfo", early.child.id())).unwrap();
    assert!(
        seen.contains(&at.display().to_string()),
        "the process does not see the mount: the test proves nothing"
    );
    let exe = std::env::current_exe().unwrap();
    let helper = exe
        .ancestors()
        .nth(2)
        .unwrap()
        .join("layerfs-sandbox-helper");
    let freed = Command::new(helper)
        .arg("free")
        .arg(&early.group)
        .status()
        .unwrap();
    assert!(freed.success(), "the free stage: {freed}");
    assert!(
        !ended(waits, Duration::from_millis(500)),
        "the free stage ended a connection of the machine"
    );
}

/// How a Workspace whose daemon is gone is closed: by the next mount of its
/// Store (all of that Store's), or by its own `workspace unmount`.
type Close = fn(&Host, &str);

const CLOSES: [(&str, Close); 2] = [
    ("mount", |host, _| {
        reclaim_daemon(host, &host.store).unwrap();
    }),
    ("unmount", |host, name| {
        assert!(discovery::forget_orphan(host, name).unwrap());
    }),
];

#[test]
fn closing_a_gone_host_workspace_ends_its_own_mount_and_never_a_newer_one_in_its_folder() {
    if let Some(reason) = unavailable() {
        eprintln!("SKIPPED stuck host daemon: {reason}");
        return;
    }
    let recorded: Close = |host, _| reclaim_daemon(host, &host.store).unwrap();
    for (how, close) in CLOSES.into_iter().chain([("recorded", recorded)]) {
        let (stuck, waits) = Stuck::start(how, None);
        let home = stuck.directory.join("home");
        disk::private_dir(&home).unwrap();
        disk::ensure(&home).unwrap();
        let folder = paths::sandbox_dir(&home, HOST_ENVIRONMENT);
        fs::create_dir_all(folder.join("workspace")).unwrap();
        let file = |number: i64| folder.join("workspace").join(format!("{number:064x}.json"));
        let at = stuck.at.to_str().unwrap();
        let record = |number: i64, name: &str, store: &str| {
            let (of, on) = (("api", store), ("main", at));
            WorkspaceRecord::mounted(format!("{number:064x}"), Some(name), of, on, number)
        };
        let host = |store: &str| {
            let mut host = local_host(&home, HOST_ENVIRONMENT).unwrap();
            host.store = store.to_owned();
            host
        };
        let left = || -> Vec<String> {
            (discovery::workspaces(&folder).unwrap().iter())
                .filter_map(|(_, record)| record.name().map(str::to_owned))
                .collect()
        };
        // Store `docs` was mounted there, its mount is gone and its record
        // is left; then Store `shop` was mounted there
        let old = record(1, "old", "docs");
        std::thread::sleep(Duration::from_millis(5));
        let new = record(2, "new", "shop");
        assert!(old.created() < new.created());
        old.write(&file(1)).unwrap();
        new.write(&file(2)).unwrap();
        close(&host("docs"), "old");
        assert!(
            !ended(waits, Duration::from_millis(500)),
            "{how}: closing the older one ended the newer one's mount"
        );
        assert_eq!(left(), ["new"], "{how}");
        old.write(&file(1)).unwrap();
        if how == "recorded" {
            use layerfs_sandbox::record::{DaemonRecord, Local};
            let host = host("shop");
            let given =
                layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), HOST_ENVIRONMENT)
                    .unwrap();
            let run = paths::run_root(&home).join(&given).join("daemon/shop");
            fs::create_dir_all(&run).unwrap();
            let process = LocalProcess::observe(stuck.child.id()).unwrap();
            let daemon = DaemonRecord::local(Local {
                platform: "linux".into(),
                name: given,
                container: "ab".repeat(32),
                runtime: "process",
                uid: layerfs_home::lock::flock::euid(),
                gid: layerfs_home::lock::flock::egid(),
                directory: run.display().to_string(),
                port: Some(9),
                process: Some((
                    process.pid,
                    process.start,
                    format!("{:032x}", process.boot.unwrap()),
                )),
                image: "local".into(),
                labels: Vec::new(),
                network: None,
            })
            .of_store("shop", 4);
            let dir = discovery::daemon_dir(&folder, "shop");
            fs::create_dir_all(&dir).unwrap();
            disk::write_record(&dir.join("record.json"), &daemon.to_record()).unwrap();
        }
        close(&host("shop"), "new");
        assert!(
            ended(waits, Duration::from_secs(3)),
            "{how}: closing the newer one left its mount"
        );
        assert_eq!(left(), ["old"], "{how}");
    }
}
