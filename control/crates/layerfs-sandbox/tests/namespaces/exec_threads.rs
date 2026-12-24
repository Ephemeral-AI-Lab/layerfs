//! A command of a namespaces Sandbox is no process and no thread of whoever
//! runs it (layerfs-project#213): the Sandbox's init stage starts it, so a
//! process that may start no task more still runs one. What a limit can
//! refuse is the command's own process, in its group: then nothing is
//! launched, no handle is told, and the same Sandbox runs a command once its
//! group admits it. Both limits are the `pids` controller's; for the first
//! the copy moves itself into a cgroup leaf that admits no further task.
#![cfg(target_os = "linux")]
use crate::lifecycle::{namespaces_available, Fixture};
use crate::thread_limit;
use layerfs_sandbox::cancel::{ExecSlot, Stop};
use layerfs_sandbox::{CommandIdentity, ExecRequest, RuntimeError, SANDBOX_HOME};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The command: it leaves `ran` in `/var/tmp`, says `out` and `err`, and
/// ends with 7.
const SCRIPT: &str = "echo ran >/var/tmp/ran; echo out; echo err >&2; exit 7";
/// Where the runtime keeps its Sandbox groups.
const GROUPS: &str = "/sys/fs/cgroup/layerfs";

/// A cgroup leaf this process moved itself into.
struct Leaf {
    path: PathBuf,
    /// The cgroup it came from, relative to `/sys/fs/cgroup`.
    from: PathBuf,
}

impl Leaf {
    /// A new leaf under the runtime's groups with this process in it;
    /// `None` where the leaf counts no tasks (no `pids` controller).
    fn enter() -> io::Result<Option<Self>> {
        let text = fs::read_to_string("/proc/self/cgroup")?;
        let from = PathBuf::from(
            text.lines()
                .find_map(|line| line.strip_prefix("0::"))
                .unwrap_or_default()
                .trim()
                .trim_start_matches('/'),
        );
        let path = Path::new(GROUPS).join(format!("thread-limit-{}", std::process::id()));
        fs::create_dir(&path)?;
        let leaf = Self { path, from };
        let mut procs = fs::OpenOptions::new()
            .write(true)
            .open(leaf.path.join("cgroup.procs"))?;
        procs.write_all(std::process::id().to_string().as_bytes())?;
        procs.flush()?;
        Ok(leaf.tasks_path().exists().then_some(leaf))
    }

    fn tasks_path(&self) -> PathBuf {
        self.path.join("pids.current")
    }

    /// Admits no further task: `pids.max` at the tasks the leaf holds now.
    fn deny(&self) -> io::Result<()> {
        let now = fs::read_to_string(self.tasks_path())?;
        fs::write(self.path.join("pids.max"), now.trim().as_bytes())
    }

    /// Admits every task again.
    fn lift(&self) {
        let _ = fs::write(self.path.join("pids.max"), "max");
    }

    /// The tasks the leaf holds.
    fn tasks(&self) -> String {
        fs::read_to_string(self.tasks_path())
            .unwrap()
            .trim()
            .to_owned()
    }

    /// How many task creations the kernel refused in the leaf.
    fn denied(&self) -> String {
        let events = fs::read_to_string(self.path.join("pids.events")).unwrap();
        events
            .lines()
            .find(|line| line.starts_with("max "))
            .unwrap_or("max ?")
            .split_whitespace()
            .last()
            .unwrap_or("?")
            .to_owned()
    }
}

impl Drop for Leaf {
    /// The limit goes first; then this process returns to its cgroup and
    /// the leaf goes.
    fn drop(&mut self) {
        self.lift();
        let back = Path::new("/sys/fs/cgroup")
            .join(&self.from)
            .join("cgroup.procs");
        if let Ok(mut procs) = fs::OpenOptions::new().write(true).open(back) {
            let _ = writeln!(procs, "{}", std::process::id());
        }
        let _ = fs::remove_dir(&self.path);
    }
}

/// The live children of thread `tid`.
fn children(tid: u32) -> Vec<String> {
    fs::read_to_string(format!("/proc/{tid}/task/{tid}/children"))
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// `path` as the Sandbox's init stage has it: through the root of its
/// inner stage, in the Sandbox's mount namespace.
fn daemon_side(sandbox: &layerfs_sandbox::namespaces::Sandbox, path: &str) -> PathBuf {
    let init = sandbox.process().unwrap().pid;
    let inner = children(init).into_iter().next().unwrap();
    PathBuf::from(format!("/proc/{inner}/root{path}"))
}

/// In the copy, which may start no task: the command its Workspace's group
/// refuses, then the same one once that group admits it.
fn exec_copy(copy: &thread_limit::Copy) {
    let fixture = Fixture::new("thread-limit");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let group = Path::new(GROUPS).join(sandbox.identity().as_str());
    let leaf = Leaf::enter()
        .unwrap()
        .expect("the runtime's groups give a pids controller");
    let request = ExecRequest {
        identity: CommandIdentity { uid: 501, gid: 20 },
        arguments: vec!["/bin/sh".into(), "-c".into(), SCRIPT.to_owned()],
        environment: Vec::new(),
        directory: SANDBOX_HOME.into(),
        stdin: None,
    };
    let mut handle = None;
    let mut told = |stop: &Stop| {
        handle = Some(stop.clone());
        Ok(())
    };
    let workspace = group.join("ws-ws1");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("pids.max"), "0").unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (tasks, mine) = (leaf.tasks(), children(std::process::id()));
    leaf.deny().unwrap();
    copy.ready();
    let refused = match sandbox.run_in(
        &request,
        Some(ExecSlot {
            workspace: "ws1",
            exec: "limit1",
            spawned: &mut told,
        }),
        &mut out,
        &mut err,
    ) {
        Ok(exit) => format!("ran with code {}", exit.code),
        Err(failure) => {
            let cause = match &failure.cause {
                RuntimeError::Io(error) => error.to_string(),
                other => format!("{other:?}"),
            };
            format!("attempted={} cause={cause}", failure.attempted)
        }
    };
    copy.limited(format!(
        "{refused} | ran={} told={} exec={} same={} tasks={} out={} err={} denied={}",
        daemon_side(&sandbox, "/var/tmp/ran").exists(),
        handle.is_some(),
        workspace.join("exec-limit1").exists(),
        mine == children(std::process::id()),
        tasks == leaf.tasks(),
        out.len(),
        err.len(),
        leaf.denied()
    ));
    fs::write(workspace.join("pids.max"), "max").unwrap();
    let mut told = |_: &Stop| Ok(());
    let slot = ExecSlot {
        workspace: "ws1",
        exec: "limit2",
        spawned: &mut told,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = (sandbox.run_in(&request, Some(slot), &mut out, &mut err)).unwrap();
    copy.restored(format!(
        "code={} out={:?} err={:?} ran={} denied={}",
        exit.code,
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err),
        daemon_side(&sandbox, "/var/tmp/ran").exists(),
        leaf.denied()
    ));
    drop(leaf);
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
    assert!(!group.exists());
}

#[test]
fn thread_limit_a_command_starts_no_task_of_its_caller_and_one_its_group_refuses_never_runs() {
    if let Some(copy) = thread_limit::copy("namespaces-exec") {
        return exec_copy(&copy);
    }
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces exec thread limit: {reason}");
        return;
    }
    let scratch =
        std::env::temp_dir().join(format!("layerfs-namespaces-limit-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).unwrap();
    let Some(mut parent) = thread_limit::Parent::start_in_cgroup(
        "namespaces-exec",
        "exec_threads::thread_limit_a_command_starts_no_task_of_its_caller_and_one_its_group_refuses_never_runs",
        &scratch,
    ) else {
        eprintln!("NOT_RUN thread_limit: this host runs no copy under Linux's pids cgroup");
        let _ = fs::remove_dir_all(&scratch);
        return;
    };
    parent.ready();
    let line = parent.limited();
    let (refusal, left) = line.split_once(" | ").unwrap_or_else(|| panic!("{line}"));
    assert_eq!(
        refusal,
        "attempted=false cause=namespaces exec: the command did not start: creating it in its \
         group: Resource temporarily unavailable (os error 11)",
        "{line}"
    );
    assert_eq!(
        left, "ran=false told=false exec=false same=true tasks=true out=0 err=0 denied=0",
        "{line}"
    );
    let line = parent.restored();
    assert_eq!(
        line,
        "code=7 out=\"out\\n\" err=\"err\\n\" ran=true denied=0"
    );
    parent.finish();
    let _ = fs::remove_dir_all(&scratch);
}

#[test]
fn a_traced_command_gives_its_steps_and_keeps_its_arguments() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED traced namespaces exec: {reason}");
        return;
    }
    let fixture = Fixture::new("traced-exec");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let request = ExecRequest {
        identity: CommandIdentity { uid: 501, gid: 20 },
        arguments: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '%s|' \"$@\"".into(),
            "_".into(),
            "one".into(),
            "two".into(),
        ],
        environment: Vec::new(),
        directory: SANDBOX_HOME.into(),
        stdin: None,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    layerfs_sandbox::runtime::trace::begin();
    let result = sandbox.run(&request, &mut out, &mut err);
    let steps = layerfs_sandbox::runtime::trace::take();
    let exit = result.unwrap();
    assert_eq!(exit.code, 0, "stderr={}", String::from_utf8_lossy(&err));
    assert_eq!(String::from_utf8_lossy(&out), "one|two|");
    assert!(
        steps.iter().any(|(name, _)| name == "exec.start"),
        "{steps:?}"
    );
    assert!(
        steps.iter().any(|(name, _)| name == "exec.run"),
        "{steps:?}"
    );
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}
