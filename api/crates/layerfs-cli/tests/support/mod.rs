//! What the CLI tests share: a home, a run with a deadline, and standard
//! streams that are closed, full or whose reader is gone.
#![allow(dead_code)]
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const LAYERFS: &str = env!("CARGO_BIN_EXE_layerfs");

/// `O_NONBLOCK`, whose value differs between the supported platforms.
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x4;

/// A run that outlasts this is a hang, not a slow machine.
const DEADLINE: Duration = Duration::from_secs(60);

/// A fresh private folder, to be used as a home or a scratch directory. One
/// that is there already is left alone, and the next name taken: two runs in
/// containers that share this folder can have the same process id.
pub fn tempdir(tag: &str) -> PathBuf {
    let base = std::env::var_os("LAYERFS_TEST_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&base).unwrap();
    let name = format!("lfs-cli-{tag}-{}", std::process::id());
    let mut dir = base.join(&name);
    let mut next = 1;
    #[cfg(unix)]
    let create = |p: &Path| std::fs::DirBuilder::new().mode(0o700).create(p);
    #[cfg(windows)]
    let create = |p: &Path| std::fs::create_dir(p);
    while let Err(error) = create(&dir) {
        assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{}", dir.display());
        dir = base.join(format!("{name}-{next}"));
        next += 1;
    }
    dir
}

/// Removes `home`, a home that calls of this test used, once the host worker
/// they may have started has ended: that worker runs on after them, and what
/// it writes last would make the folder again. When the test has already
/// failed, only the folder is removed, since a second panic would abort the
/// process; a worker may then still make it again.
pub fn remove_home(home: &Path) {
    if std::thread::panicking() {
        let _ = std::fs::remove_dir_all(home);
        return;
    }
    #[cfg(all(feature = "machine", unix))]
    end_host_worker(home);
    std::fs::remove_dir_all(home).unwrap();
}

/// Ends the host worker of `home`, if one runs or is starting, and returns
/// once it is gone.
#[cfg(all(feature = "machine", unix))]
fn end_host_worker(home: &Path) {
    use layerfs_home::disk::paths;
    let held = |lock: &Path| match std::fs::File::open(lock) {
        Ok(file) => !layerfs_home::lock::flock::try_lock(&file, true).unwrap(),
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => panic!("{}: {error}", lock.display()),
    };
    let until = Instant::now() + DEADLINE;
    let freed = |lock: &Path| {
        while held(lock) {
            assert!(Instant::now() < until, "{} stays held", lock.display());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // a worker holds the first lock while it starts, the second for its life
    freed(&paths::host_worker_startup_lock(home));
    let life = paths::host_worker_lock(home);
    if held(&life) {
        // The stop tells the worker to end before it looks for what else
        // holds the machine, so a refusal (`InUse` after a host mount) is
        // no failure here: the lock says when the worker is gone.
        let host = layerfs_home::names::HOST_MACHINE;
        run(&mut layerfs(home, &["machine", "stop", host, "--force"]));
        freed(&life);
    }
}

/// Most command tests assert the machine-readable answer; opt into it explicitly.
pub fn layerfs<S: AsRef<std::ffi::OsStr>>(home: &Path, words: &[S]) -> Command {
    let standard_call = words.first().is_some_and(|first| {
        let first = first.as_ref();
        !first.to_string_lossy().starts_with('-') && first != "help" && first != "worker"
    }) && words.len() >= 2;
    let chosen = words
        .iter()
        .any(|word| matches!(word.as_ref().to_str(), Some("--json" | "--text")));
    if standard_call && !chosen {
        let mut command = bare_layerfs(home, &words[..2]);
        command.arg("--json").args(&words[2..]);
        command
    } else {
        bare_layerfs(home, words)
    }
}

/// Run with exactly the given words, including when testing default text.
pub fn bare_layerfs<S: AsRef<std::ffi::OsStr>>(home: &Path, words: &[S]) -> Command {
    #[cfg(unix)]
    let mut command = Command::new(LAYERFS);
    // A transferred test binary cannot use the build machine's absolute
    // Cargo path. The Windows test runner can supply the verified binary.
    #[cfg(windows)]
    let mut command = {
        let path = std::env::var_os("LAYERFS_TEST_CLI")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(LAYERFS));
        assert!(path.is_absolute() && path.is_file());
        Command::new(path)
    };
    command
        .args(words)
        .env("LAYERFS_ROOT", crate::root::root_of(home))
        .stdin(Stdio::null());
    command
}

/// Waits for `child` to end; kills it and fails once the deadline passes.
pub fn finish(mut child: Child) -> Output {
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let until = Instant::now() + DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("layerfs did not end within {DEADLINE:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

/// Waits for `child`, which was signalled, to end: its status, or a failed
/// test once the deadline passes (the child is killed and reaped first).
pub fn ended(child: &mut Child) -> ExitStatus {
    let until = Instant::now() + DEADLINE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("layerfs did not end within {DEADLINE:?} of its signal");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sends `signal` to `child`, a `layerfs` call, and returns once the call
/// has taken it: the signal is no longer pending, and the call's
/// `layerfs-signals` thread (`signals.rs`), asleep in its signal wait
/// before, has gone to sleep again since the signal woke it. That thread
/// asks the call's stop between the two waits, so a test that frees what
/// the call waits for only after this cannot race the stop
/// (layerfs-project#373 N6). Linux only: it reads `/proc`. A call that ends
/// first, or a deadline, fails the test.
#[cfg(target_os = "linux")]
pub fn signal_taken(child: &mut Child, signal: nix::sys::signal::Signal) {
    let pid = child.id();
    let until = Instant::now() + DEADLINE;
    let waited = |child: &mut Child, what: &str| {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("layerfs ended before {what}: {status:?}");
        }
        assert!(
            Instant::now() < until,
            "layerfs: no {what} within {DEADLINE:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    let (task, before) = loop {
        if let Some(asleep) = signal_thread(pid) {
            break asleep;
        }
        waited(child, "signal thread asleep in its wait");
    };
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal).unwrap();
    loop {
        let again = task_asleep(pid, &task).is_some_and(|switches| switches > before);
        if again && !pending(pid, signal) {
            return;
        }
        waited(child, "signal taken");
    }
}

/// The `layerfs-signals` task of `pid` while it sleeps: its id and its
/// voluntary context switches so far.
#[cfg(target_os = "linux")]
fn signal_thread(pid: u32) -> Option<(String, u64)> {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    tasks.flatten().find_map(|task| {
        let id = task.file_name().to_string_lossy().into_owned();
        let comm = std::fs::read_to_string(task.path().join("comm")).ok()?;
        (comm.trim_end() == "layerfs-signals")
            .then(|| task_asleep(pid, &id).map(|switches| (id, switches)))
            .flatten()
    })
}

/// Task `task` of `pid`'s voluntary context switches, while it sleeps (`S`).
#[cfg(target_os = "linux")]
fn task_asleep(pid: u32, task: &str) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/task/{task}/status")).ok()?;
    let field =
        |name: &str| (status.lines()).find_map(|line| line.strip_prefix(name).map(str::trim));
    if !field("State:")?.starts_with('S') {
        return None;
    }
    field("voluntary_ctxt_switches:")?.parse().ok()
}

/// Whether `signal` is still pending for process `pid`.
#[cfg(target_os = "linux")]
fn pending(pid: u32, signal: nix::sys::signal::Signal) -> bool {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return true;
    };
    let bit = 1u64 << (signal as u32 - 1);
    (status.lines())
        .filter_map(|line| {
            line.strip_prefix("SigPnd:")
                .or(line.strip_prefix("ShdPnd:"))
        })
        .any(|mask| u64::from_str_radix(mask.trim(), 16).map_or(true, |mask| mask & bit != 0))
}

/// Reads `pipe` to its end on its own thread, so a large output never
/// fills the pipe and stops the child.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

/// Runs `command` with stdout and stderr captured.
pub fn run(command: &mut Command) -> Output {
    finish(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

/// Runs `command` with `stdin` written to it, then closed.
pub fn run_with_stdin(command: &mut Command, stdin: &[u8]) -> Output {
    use std::io::Write;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    finish(child)
}

/// A pipe whose reader has already gone: any write to it fails with
/// `EPIPE`, whenever the child writes. A fifo is opened for reading, then
/// for writing, and the reader is dropped before the child starts.
#[cfg(unix)]
pub fn broken_pipe(tag: &str) -> Stdio {
    let dir = tempdir(&format!("fifo-{tag}"));
    let path = dir.join("pipe");
    assert!(Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap()
        .success());
    // O_NONBLOCK, so the open for reading does not wait for a writer
    let reader = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(&path)
        .unwrap();
    let writer = OpenOptions::new().write(true).open(&path).unwrap();
    drop(reader);
    std::fs::remove_dir_all(dir).unwrap();
    Stdio::from(writer)
}

/// A device every write to which fails with `ENOSPC` (Linux has `/dev/full`).
#[cfg(target_os = "linux")]
fn full() -> Stdio {
    Stdio::from(OpenOptions::new().write(true).open("/dev/full").unwrap())
}

/// The standard-stream sinks every write to which fails, by name: a pipe
/// whose reader has gone, and on Linux a full device.
#[cfg(unix)]
pub fn failing_sinks(tag: &str) -> Vec<(&'static str, Stdio)> {
    let sinks = vec![("broken pipe", broken_pipe(tag))];
    #[cfg(target_os = "linux")]
    let sinks = {
        let mut sinks = sinks;
        sinks.push(("/dev/full", full()));
        sinks
    };
    sinks
}

/// A child pipe can have a relay that accepts the CLI's first write.
/// Give the child a read-only handle and check it rejects writes directly.
#[cfg(windows)]
pub fn failing_sinks(_tag: &str) -> Vec<(&'static str, Stdio)> {
    use std::io::Write;
    let mut sink = std::fs::File::open("NUL").unwrap();
    assert_eq!(
        sink.write(b"x").unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    vec![("read-only handle", Stdio::from(sink))]
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
