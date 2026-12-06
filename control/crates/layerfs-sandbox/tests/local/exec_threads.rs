//! A command of a process Sandbox whose waiting thread the OS refused to
//! start (layerfs-project#213): the command is the error, with nothing
//! launched, and the same Sandbox runs it once threads are admitted.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use crate::thread_limit;
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::process::Sandbox;
use layerfs_sandbox::{CommandIdentity, ContainerId, ExecRequest, RuntimeError};
use std::path::Path;

/// The command: it leaves `ran` in the proof folder, says `out` and `err`,
/// and ends with 7.
const SCRIPT: &str = "echo ran > \"$LIMIT_PROOF/ran\"; echo out; echo err >&2; exit 7";

/// In the copy: the command refused under the limit, then the same once the
/// limit is gone.
fn exec_copy(copy: &thread_limit::Copy) {
    let base = copy.arg();
    let sandbox = reopened(&base);
    let request = request(&base);
    copy.ready();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (before, tasks) = (open_fds(), threads());
    let refused = match sandbox.run(&request, &mut out, &mut err) {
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
        "{refused} | ran={} out={} err={} fds={before}->{} tasks={tasks}->{}",
        base.join("ran").exists(),
        out.len(),
        err.len(),
        open_fds(),
        threads()
    ));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = sandbox.run(&request, &mut out, &mut err).unwrap();
    copy.restored(format!(
        "code={} out={:?} err={:?} ran={} tasks={tasks}->{}",
        exit.code,
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err),
        base.join("ran").exists(),
        threads()
    ));
}

#[test]
fn thread_limit_a_command_whose_waiter_did_not_start_is_refused_with_nothing_launched() {
    if let Some(copy) = thread_limit::copy("process-exec") {
        return exec_copy(&copy);
    }
    let base = std::env::temp_dir().join(format!("layerfs-exec-threads-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let Some(mut parent) = thread_limit::Parent::start(
        "process-exec",
        "exec_threads::thread_limit_a_command_whose_waiter_did_not_start_is_refused_with_nothing_launched",
        &base,
    ) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        let _ = std::fs::remove_dir_all(&base);
        return;
    };
    parent.deny();
    let line = parent.limited();
    let (refusal, left) = line.split_once(" | ").unwrap_or_else(|| panic!("{line}"));
    assert_eq!(
        refusal, "attempted=false cause=Resource temporarily unavailable (os error 11)",
        "{line}"
    );
    let (left, after) = left.split_once(" fds=").unwrap_or_else(|| panic!("{line}"));
    assert_eq!(left, "ran=false out=0 err=0", "{line}");
    // descriptors and threads: before the command -> after its refusal
    let (descriptors, tasks) = after
        .split_once(" tasks=")
        .unwrap_or_else(|| panic!("{line}"));
    for same in [descriptors, tasks] {
        let (before, after) = same.split_once("->").unwrap_or_else(|| panic!("{line}"));
        assert_eq!(
            before, after,
            "the refused command left something behind: {line}"
        );
    }
    let line = parent.restored();
    let tasks = line
        .strip_prefix("code=7 out=\"out\\n\" err=\"err\\n\" ran=true tasks=")
        .unwrap_or_else(|| panic!("{line}"));
    let (before, after) = tasks.split_once("->").unwrap_or_else(|| panic!("{line}"));
    assert_eq!(before, after, "a thread of the command stayed: {line}");
    parent.finish();
    let _ = std::fs::remove_dir_all(&base);
}

/// A process Sandbox standing on this process itself, so it is live as long
/// as the test runs. Its folder exists, where its commands' groups are named.
fn reopened(base: &Path) -> Sandbox {
    std::fs::create_dir_all(base.join("box")).unwrap();
    Sandbox::reopen(
        base.join("box"),
        ContainerId::parse(&"a".repeat(64)).unwrap(),
        LocalProcess::observe(std::process::id()).unwrap(),
        1,
        Vec::new(),
    )
    .unwrap()
}

fn nonroot_identity() -> CommandIdentity {
    match nix::unistd::Uid::effective().as_raw() {
        0 => CommandIdentity {
            uid: 65534,
            gid: 65534,
        },
        uid => CommandIdentity {
            uid,
            gid: nix::unistd::Gid::effective().as_raw(),
        },
    }
}

/// [`SCRIPT`] in the proof folder, as a non-root user.
fn request(base: &Path) -> ExecRequest {
    ExecRequest {
        identity: nonroot_identity(),
        arguments: vec!["/bin/sh".into(), "-c".into(), SCRIPT.to_owned()],
        environment: vec![format!("LIMIT_PROOF={}", base.display())],
        directory: base.display().to_string(),
        stdin: None,
    }
}

/// The threads of this process (Linux's `/proc`; 0 elsewhere).
fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, |tasks| tasks.count())
}

/// The descriptors this process holds (Linux's `/proc`; 0 elsewhere).
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, |descriptors| descriptors.count())
}

struct FailingWrite;

impl std::io::Write for FailingWrite {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("sink broke"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct PanickingWrite;

impl std::io::Write for PanickingWrite {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        panic!("sink panicked mid-stream");
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn drive_failure_from_output_sink_marks_command_attempted() {
    use std::os::unix::fs::PermissionsExt;
    let base = std::env::temp_dir().join(format!("layerfs-exec-drive-err-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let sandbox = reopened(&base);
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
    let request = ExecRequest {
        identity: nonroot_identity(),
        arguments: vec!["/bin/sh".into(), "-c".into(), "echo out".into()],
        environment: Vec::new(),
        directory: base.display().to_string(),
        stdin: None,
    };
    let (mut out, mut err) = (FailingWrite, Vec::new());
    let failure = sandbox.run(&request, &mut out, &mut err).unwrap_err();
    assert!(
        failure.attempted,
        "a command that started must report attempted=true: {failure:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn sink_panic_still_joins_waiter_before_unwinding() {
    use std::os::unix::fs::PermissionsExt;
    let base = std::env::temp_dir().join(format!("layerfs-exec-sink-panic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let sandbox = reopened(&base);
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
    let marker = base.join("done");
    let request = ExecRequest {
        identity: nonroot_identity(),
        arguments: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo out; sleep 0.05; touch \"{}\"", marker.display()),
        ],
        environment: Vec::new(),
        directory: base.display().to_string(),
        stdin: None,
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (mut out, mut err) = (PanickingWrite, Vec::new());
        sandbox.run(&request, &mut out, &mut err)
    }));
    assert!(result.is_err());
    assert!(
        marker.exists(),
        "Waiter::drop must join layerfs-exec-wait so the child finishes before unwind exits"
    );
    let _ = std::fs::remove_dir_all(&base);
}
