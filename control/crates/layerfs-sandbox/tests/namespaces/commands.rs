//! How a namespaces Sandbox's init stage starts commands: what a command
//! runs travels as one text and back, a message that is not one starts
//! nothing and ends nothing, a command outlives whoever asked for it, one
//! that cannot start says why, many at once each get their own end, and a
//! Sandbox whose stage takes no commands runs none.
#![cfg(target_os = "linux")]
use crate::lifecycle::{namespaces_available, run, started, Fixture};
use layerfs_sandbox::cancel::{ExecSlot, Stop};
use layerfs_sandbox::namespaces::{Inherited, Program, Sandbox, Start, LIMIT_NAMES, NO_COMMANDS};
use layerfs_sandbox::{CommandIdentity, ExecRequest, RuntimeError, SANDBOX_HOME};
use std::fs::{self, File};
use std::io::{IoSlice, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const USER: CommandIdentity = CommandIdentity { uid: 501, gid: 20 };

pub(crate) fn program(arguments: &[&str]) -> Program {
    Program {
        identity: USER,
        directory: SANDBOX_HOME.to_owned(),
        arguments: arguments.iter().map(|text| (*text).to_owned()).collect(),
        environment: vec![
            ("PATH".to_owned(), "/bin".to_owned()),
            ("EMPTY".to_owned(), String::new()),
            ("EQUALS".to_owned(), "a=b\nc".to_owned()),
        ],
        inherited: Inherited::of_this_process().expect("this process's settings"),
    }
}

fn request(arguments: &[&str]) -> ExecRequest {
    ExecRequest {
        identity: USER,
        arguments: arguments.iter().map(|text| (*text).to_owned()).collect(),
        environment: Vec::new(),
        directory: SANDBOX_HOME.to_owned(),
        stdin: None,
    }
}

#[test]
fn what_a_command_runs_travels_whole_or_not_at_all() {
    let whole = program(&["/bin/sh", "-c", "echo \"$1\"", "", "é"]);
    let bytes = whole.encode();
    // cut anywhere, as by an asker killed while it wrote
    for cut in 0..bytes.len() {
        assert_eq!(Program::decode(&bytes[..cut]), None, "{cut}");
    }
    assert_eq!(Program::decode(&bytes), Some(whole));
    // the asking process's settings travel whole too
    let mut chosen = program(&["/bin/echo", "settings"]);
    chosen.inherited = Inherited {
        umask: 0o007,
        nice: 5,
        cpus: vec![0, 2],
        limits: vec![(300, 400); LIMIT_NAMES.len()],
    };
    let bytes = chosen.encode();
    for cut in 0..bytes.len() {
        assert_eq!(Program::decode(&bytes[..cut]), None, "{cut}");
    }
    assert_eq!(Program::decode(&bytes), Some(chosen));
    // or not a program at all
    for other in [
        &b"501\x0020\0/\x000\x000\0"[..],
        b"501\x0020\0/\0-1\x000\0a\0",
        b"0\x0020\0/\x001\x000\0a\0",
        b"501\x000\0/\x001\x000\0a\0",
        b"501\x0020\0/\x0018446744073709551615\x000\0a\0",
        b"501\x0020\0/\x001\x001\0a\0NOVALUE\0",
        b"501\x0020\0/\x001\x000\0a\0A=1\0",
        b"501\x0020\0/\x001\x000\0a\xff\0",
        b"501\x0020\0/\x001\x000\0a",
        b"\0",
        b"",
    ] {
        assert_eq!(Program::decode(other), None, "{other:?}");
    }
}

/// The leaf of `sandbox`'s group.
fn leaf(sandbox: &Sandbox) -> PathBuf {
    let groups = Path::new("/sys/fs/cgroup/layerfs");
    groups.join(sandbox.identity().as_str()).join("init")
}

/// The other ends of a message sent by hand.
pub(crate) struct Asked {
    setup: UnixStream,
    ended: File,
}

/// Asks the init stage of the Sandbox in `folder` for a command in `group`
/// whose text is `text`, its output nowhere.
pub(crate) fn ask(group: &Path, folder: &Path, text: &[u8]) -> Asked {
    let (setup, theirs) = UnixStream::pair().unwrap();
    let pipe = || nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).unwrap();
    let ((ended, their_ended), null) = (pipe(), File::create("/dev/null").unwrap());
    let start = Start {
        setup: theirs,
        ended: their_ended,
        group: File::open(group).unwrap().into(),
        stdout: null.try_clone().unwrap().into(),
        stderr: null.into(),
        stdin: None,
    };
    start.ask(folder).unwrap();
    let mut asked = Asked {
        setup,
        ended: ended.into(),
    };
    let _ = asked.setup.write_all(text);
    let _ = asked.setup.shutdown(std::net::Shutdown::Write);
    asked
}

impl Asked {
    /// Why it did not run, and how many bytes said how it ended.
    pub(crate) fn end(mut self) -> (String, usize) {
        let (mut why, mut end) = (String::new(), Vec::new());
        let _ = self.setup.read_to_string(&mut why);
        self.ended.read_to_end(&mut end).unwrap();
        (why, end.len())
    }
}

/// Sends one datagram with `descriptors` to the init stage by hand.
fn datagram(folder: &Path, descriptors: &[OwnedFd]) {
    use rustix::net::{
        sendmsg_addr, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix,
    };
    let folder = File::open(folder).unwrap();
    let at = format!(
        "/proc/self/fd/{}/commands",
        std::os::fd::AsRawFd::as_raw_fd(&folder)
    );
    let descriptors: Vec<_> = descriptors.iter().map(AsFd::as_fd).collect();
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !descriptors.is_empty() {
        assert!(control.push(SendAncillaryMessage::ScmRights(&descriptors)));
    }
    sendmsg_addr(
        UnixDatagram::unbound().unwrap(),
        &SocketAddrUnix::new(at).unwrap(),
        &[IoSlice::new(b"anything at all")],
        &mut control,
        SendFlags::empty(),
    )
    .unwrap();
}

#[test]
fn a_message_that_is_no_command_starts_nothing_and_ends_nothing() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces broken messages: {reason}");
        return;
    }
    let fixture = Fixture::new("broken");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let folder = fixture.directory("sandbox-1");
    let stage = sandbox.process().unwrap();
    // a command that runs through all of it
    let sleep = program(&["/bin/sleep", "600"]).encode();
    let running = ask(&leaf(&sandbox), &folder, &sleep);
    for count in [0, 1, 4, 7, 12] {
        let descriptors: Vec<OwnedFd> = (0..count)
            .map(|_| File::open("/dev/null").unwrap().into())
            .collect();
        datagram(&folder, &descriptors);
    }
    // the right number of descriptors, none of them what they should be
    let wrong: Vec<OwnedFd> = (0..5)
        .map(|_| File::open("/dev/null").unwrap().into())
        .collect();
    datagram(&folder, &wrong);
    // whole messages whose text is no program
    for text in [
        &b""[..],
        b"nonsense",
        b"501\x0020\0/\x005\x000\0a\0",
        &[0xff; 70_000],
    ] {
        let (why, end) = ask(&leaf(&sandbox), &folder, text).end();
        assert_eq!(why, "what to run is not readable");
        assert_eq!(end, 12, "its process was not reaped");
    }
    // the stage and the command it runs are as they were, and it takes more
    assert!(stage.alive());
    let (code, out, _) = run(&sandbox, &["/bin/echo", "still here"], &[]);
    assert_eq!((code, out.as_str()), (0, "still here\n"));
    sandbox.stop(5).unwrap();
    // the Sandbox's end took the stage, so nobody said how that one ended
    assert_eq!(running.end(), (String::new(), 0));
    sandbox.delete().unwrap();
}

#[test]
fn a_command_whose_asker_is_gone_runs_to_its_end() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces abandoned command: {reason}");
        return;
    }
    let fixture = Fixture::new("abandoned");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let folder = fixture.directory("sandbox-1");
    let script = "/bin/sleep 0.3; /bin/echo > /var/tmp/ended";
    let text = program(&["/bin/sh", "-c", script]).encode();
    drop(ask(&leaf(&sandbox), &folder, &text));
    let marker = folder.join("rootfs/upper/var/tmp/ended");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(marker.exists(), "the command ended with its asker");
    assert_eq!(run(&sandbox, &["/bin/echo", "next"], &[]).0, 0);
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}

#[test]
fn a_command_that_cannot_start_says_why_and_leaves_nothing() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces unstartable command: {reason}");
        return;
    }
    let fixture = Fixture::new("unstartable");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let group = Path::new("/sys/fs/cgroup/layerfs").join(sandbox.identity().as_str());
    let mut nowhere = request(&["/bin/echo", "ran"]);
    nowhere.directory = "/nowhere".to_owned();
    for (request, name) in [
        (nowhere, "/bin/echo"),
        (request(&["no-such-program"]), "no-such-program"),
    ] {
        // told before its process tries: the handle then names nothing
        let mut handle = None;
        let mut told = |stop: &Stop| -> std::io::Result<()> {
            handle = Some(stop.clone());
            Ok(())
        };
        let slot = ExecSlot {
            workspace: "ws1",
            exec: "e1",
            spawned: &mut told,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let failure = (sandbox.run_in(&request, Some(slot), &mut out, &mut err)).unwrap_err();
        assert!(!failure.attempted);
        assert_eq!(
            failure.cause.to_string(),
            format!(
                "runtime I/O: namespaces exec: the command did not start: starting {name}: No \
                 such file or directory (os error 2)"
            )
        );
        let stop = handle.expect("its handle");
        assert!(!layerfs_sandbox::cancel::running(&stop).unwrap());
        assert!(!group.join("ws-ws1").join("exec-e1").exists());
    }
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}

#[test]
fn many_commands_at_once_each_get_their_own_end_and_streams() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces parallel commands: {reason}");
        return;
    }
    let fixture = Fixture::new("parallel");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    // longer than a socket or a pipe holds at once
    let long = "x".repeat(120 * 1024);
    std::thread::scope(|scope| {
        for number in 0..64 {
            let (sandbox, long) = (&sandbox, &long);
            scope.spawn(move || {
                let script =
                    "/bin/cat; /bin/echo \"$1 $LONG\" >&2; [ $1 -lt 60 ] || kill -9 $$; exit $1";
                let mut request = request(&["/bin/sh", "-c", script, "_", &number.to_string()]);
                request.environment = vec![format!("LONG={long}"), format!("OTHER={long}")];
                request.stdin = Some(format!("{number}:{long}").into_bytes());
                let (mut out, mut err) = (Vec::new(), Vec::new());
                let exit = sandbox.run(&request, &mut out, &mut err).unwrap();
                assert_eq!(exit.code, if number < 60 { number } else { 137 });
                assert_eq!(out, format!("{number}:{long}").into_bytes());
                assert_eq!(err, format!("{number} {long}\n").into_bytes());
                assert!(!exit.output_held);
            });
        }
    });
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}

/// The init stage is what reaps a command: where it alone is killed, the
/// commands run on, their askers hear that nobody saw them end, the Sandbox
/// takes no further one, and its stop ends what is left.
#[test]
fn a_command_whose_init_stage_was_killed_runs_on_and_ends_without_a_status() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces killed init stage: {reason}");
        return;
    }
    let fixture = Fixture::new("stage-killed");
    let provider = fixture.provider().unwrap();
    let sandbox = Arc::new(fixture.launch(&provider, "sandbox-1").unwrap());
    let group = Path::new("/sys/fs/cgroup/layerfs").join(sandbox.identity().as_str());
    let stage = sandbox.process().unwrap();
    let (stop, thread) = started(&sandbox, "e1", "exec /bin/sleep 600");
    let Stop::Cgroup { path } = &stop else {
        unreachable!()
    };
    let procs = || fs::read_to_string(path.join("cgroup.procs")).unwrap();
    let command = procs();
    assert!(!command.is_empty());
    let pid = nix::unistd::Pid::from_raw(stage.pid as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
    let failure = thread.join().unwrap().unwrap_err();
    assert!(failure.contains("without a status"), "{failure}");
    assert_eq!(procs(), command, "the command ended with the stage");
    let sandbox = Arc::try_unwrap(sandbox).unwrap();
    let request = request(&["/bin/echo", "ran"]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let failure = (sandbox.run(&request, &mut out, &mut err)).unwrap_err();
    assert!(!failure.attempted, "{:?}", failure.cause);
    assert!(out.is_empty());
    // a Sandbox found stopped admits its single Delete alone; its group,
    // left with the inner stage and the command, is ended and removed, not
    // refused as running (F3)
    let record = sandbox.record().expect("its record");
    let mut stopped = provider
        .reopen_stopped(sandbox.identity(), &record)
        .unwrap();
    stopped.delete().unwrap();
    assert!(!group.exists(), "the Sandbox left its group");
}

/// A Sandbox an earlier build made has no socket for commands: this build
/// refuses them, with nothing run, rather than start one another way.
#[test]
fn a_sandbox_whose_init_stage_takes_no_commands_runs_none() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces Sandbox without a socket: {reason}");
        return;
    }
    let fixture = Fixture::new("socketless");
    let provider = fixture.provider().unwrap();
    let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
    let folder = fixture.directory("sandbox-1");
    fs::remove_file(folder.join("commands")).unwrap();
    let request = request(&["/bin/sh", "-c", "/bin/echo > /var/tmp/ran"]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let failure = (sandbox.run(&request, &mut out, &mut err)).unwrap_err();
    assert!(!failure.attempted);
    assert!(
        matches!(failure.cause, RuntimeError::Unsupported(why) if why == NO_COMMANDS),
        "{:?}",
        failure.cause
    );
    assert!(!folder.join("rootfs/upper/var/tmp/ran").exists());
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}

/// A command that a real-time signal from 32 to 64 ends answers 128 plus
/// that signal's number. The stage reads the raw wait status, so no signal
/// goes unnamed: the stage stays, the Sandbox takes further commands, and
/// another command running throughout answers its own exit code (F1).
#[test]
fn a_command_a_real_time_signal_ends_answers_it_and_leaves_the_stage() {
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces real-time signals: {reason}");
        return;
    }
    let fixture = Fixture::new("rt-signals");
    let provider = fixture.provider().unwrap();
    let sandbox = Arc::new(fixture.launch(&provider, "sandbox-1").unwrap());
    let stage = sandbox.process().unwrap();
    // another command runs throughout, and answers its own code at its end
    let (_, other) = started(
        &sandbox,
        "e-other",
        "/bin/sleep 1; /bin/echo other-done; exit 7",
    );
    for (signal, expected) in [("32", 160), ("34", 162), ("64", 192)] {
        // the sleep after the kill runs only if the signal did not end it
        let (code, out, err) = run(
            &sandbox,
            &["/bin/sh", "-c", &format!("kill -{signal} $$; /bin/sleep 1")],
            &[],
        );
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (expected, "", ""),
            "signal {signal}"
        );
        assert_eq!(
            sandbox.process().map(|process| process.pid),
            Some(stage.pid),
            "the stage was replaced after signal {signal}"
        );
        assert!(stage.alive(), "the stage ended on signal {signal}");
        let (code, out, _) = run(&sandbox, &["/bin/echo", "next"], &[]);
        assert_eq!((code, out.as_str()), (0, "next\n"), "signal {signal}");
    }
    assert_eq!(
        other.join().unwrap(),
        Ok(7),
        "the other command ended wrong"
    );
    let mut sandbox = Arc::try_unwrap(sandbox).unwrap();
    sandbox.stop(5).unwrap();
    sandbox.delete().unwrap();
}

/// The settings an [`Inherited`] carries reach a command's process before
/// its exec: its umask, nice value, CPU affinity and resource limits (F6).
#[test]
fn inherited_settings_are_applied_before_exec() {
    let mut settings = Inherited::of_this_process().expect("this process's settings");
    settings.umask = 0o007;
    settings.nice = settings.nice.saturating_add(3);
    let first = settings.cpus[0];
    settings.cpus = vec![first];
    let nofile = LIMIT_NAMES
        .iter()
        .position(|name| *name == "NOFILE")
        .expect("RLIMIT_NOFILE is carried");
    settings.limits[nofile] = (256, 256);
    let mut command = std::process::Command::new("/bin/sh");
    command.args([
        "-c",
        "umask; nice; ulimit -n; grep Cpus_allowed_list /proc/self/status",
    ]);
    let applied = settings.clone();
    // SAFETY: the hook runs in the child between fork and exec; `apply`
    // makes system calls only and allocates nothing.
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(move || applied.apply());
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    let words: Vec<&str> = text.split_whitespace().collect();
    let (nice, cpu) = (settings.nice.to_string(), first.to_string());
    assert_eq!(
        words,
        vec!["0007", &nice, "256", "Cpus_allowed_list:", &cpu],
        "{text:?}"
    );
}

/// A creator that ignores SIGCHLD, SIGINT and SIGHUP still gets commands
/// that end promptly and inherit none of those ignores (F6). The creator is
/// this test binary re-run for this one test with the signals ignored, so
/// no other test's process has its dispositions changed.
#[test]
fn commands_of_a_creator_that_ignores_signals_end_and_take_no_ignores() {
    if std::env::var_os("LAYERFS_NAMESPACES_SIGNAL_CREATOR").is_some() {
        // this process is the Sandbox's creator, with the signals ignored;
        // the setup below needs SIGCHLD default (its own commands wait)
        // SAFETY: signal(2) with SIG_DFL or SIG_IGN in this test process only.
        let set = |signal: i32, handler: nix::libc::sighandler_t| {
            unsafe { nix::libc::signal(signal, handler) };
        };
        let signals = [nix::libc::SIGCHLD, nix::libc::SIGINT, nix::libc::SIGHUP];
        for signal in signals {
            set(signal, nix::libc::SIG_DFL);
        }
        let fixture = Fixture::new("signal-creator-child");
        let provider = fixture.provider().unwrap();
        // the Sandbox is created while the signals are ignored
        for signal in signals {
            set(signal, nix::libc::SIG_IGN);
        }
        let mut sandbox = fixture.launch(&provider, "sandbox-1").unwrap();
        for signal in signals {
            set(signal, nix::libc::SIG_DFL);
        }
        let started = Instant::now();
        let (code, out, err) = run(
            &sandbox,
            &[
                "/bin/sh",
                "-c",
                "/bin/echo ran; grep SigIgn /proc/self/status",
            ],
            &[],
        );
        assert_eq!((code, err.as_str()), (0, ""), "{out:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the command did not end promptly: {:?}",
            started.elapsed()
        );
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.first().copied(), Some("ran"), "{out:?}");
        let mask = u32::from_str_radix(
            lines
                .get(1)
                .and_then(|line| line.split_whitespace().nth(1))
                .expect("SigIgn in /proc/self/status"),
            16,
        )
        .expect("a hex signal mask");
        assert_eq!(
            mask & 0b11,
            0,
            "SIGHUP or SIGINT reached the command: {out:?}"
        );
        sandbox.stop(5).unwrap();
        sandbox.delete().unwrap();
        return;
    }
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces signal creator: {reason}");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let mut command = std::process::Command::new(exe);
    command
        .args([
            "--exact",
            "commands::commands_of_a_creator_that_ignores_signals_end_and_take_no_ignores",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("LAYERFS_NAMESPACES_SIGNAL_CREATOR", "1");
    // SAFETY: the hook runs in the child between fork and exec; it sets
    // signal dispositions and an alarm with plain system calls.
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(|| {
            for signal in [nix::libc::SIGCHLD, nix::libc::SIGINT, nix::libc::SIGHUP] {
                nix::libc::signal(signal, nix::libc::SIG_IGN);
            }
            // a stage that hangs the Exec ends this child, not the suite
            nix::libc::alarm(30);
            Ok(())
        });
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "the creator's test failed: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Near the init stage's descriptor limit a command without standard input
/// is refused "Too many open files"; a command with standard input, whose
/// six descriptors no longer fit, answers "the command did not start" with
/// why instead of "ended without a status" (N3). The Sandbox is created by
/// this test binary re-run for this one test with a small descriptor limit,
/// then its own limit is raised again so it can be the asker at full size.
#[test]
fn a_command_with_stdin_near_the_stage_descriptor_limit_says_why_it_did_not_start() {
    if std::env::var_os("LAYERFS_NAMESPACES_LOW_DESCRIPTORS").is_some() {
        if let Some(reason) = namespaces_available() {
            eprintln!("SKIPPED namespaces low descriptors: {reason}");
            return;
        }
        nix::sys::resource::setrlimit(
            nix::sys::resource::Resource::RLIMIT_NOFILE,
            1_048_576,
            1_048_576,
        )
        .expect("raising this test's own descriptor limit");
        let fixture = Fixture::new("low-fds-child");
        let provider = fixture.provider().unwrap();
        // the Sandbox's creator has `ulimit -n 64`: its init stage inherits 64
        nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE, 64, 64).unwrap();
        let sandbox = Arc::new(fixture.launch(&provider, "sandbox-1").unwrap());
        nix::sys::resource::setrlimit(
            nix::sys::resource::Resource::RLIMIT_NOFILE,
            1_048_576,
            1_048_576,
        )
        .unwrap();
        // start sleeping commands without input until the stage's own limit
        // refuses one
        let mut running = Vec::new();
        let mut refusal = None;
        for number in 0..200 {
            let (sent, told) = std::sync::mpsc::channel();
            let sandbox = sandbox.clone();
            let name = format!("e{number}");
            let thread = std::thread::spawn(move || {
                let request = ExecRequest {
                    identity: USER,
                    arguments: vec!["/bin/sleep".into(), "60".into()],
                    environment: Vec::new(),
                    directory: SANDBOX_HOME.into(),
                    stdin: None,
                };
                let mut sent = Some(sent);
                let mut spawned = |stop: &Stop| {
                    if let Some(sent) = sent.take() {
                        let _ = sent.send(stop.clone());
                    }
                    Ok(())
                };
                let slot = ExecSlot {
                    workspace: "ws1",
                    exec: &name,
                    spawned: &mut spawned,
                };
                let (mut out, mut err) = (Vec::new(), Vec::new());
                sandbox
                    .run_in(&request, Some(slot), &mut out, &mut err)
                    .map(|exit| exit.code)
                    .map_err(|failure| failure.cause.to_string())
            });
            match told.recv_timeout(Duration::from_secs(10)) {
                Ok(_stop) => running.push(thread),
                Err(_) => {
                    refusal = Some(thread.join().unwrap().unwrap_err());
                    break;
                }
            }
        }
        let refusal = refusal.expect("one command without input is refused at the limit");
        assert!(refusal.contains("did not start"), "{refusal}");
        assert!(refusal.contains("Too many open files"), "{refusal}");
        // with only five free descriptors, the six-descriptor message is cut
        // after its setup socket: the asker is told why nothing ran
        let request = ExecRequest {
            identity: USER,
            arguments: vec!["/bin/cat".into()],
            environment: Vec::new(),
            directory: SANDBOX_HOME.into(),
            stdin: Some(b"x".to_vec()),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let failure = (sandbox.run(&request, &mut out, &mut err)).unwrap_err();
        assert!(!failure.attempted, "{:?}", failure.cause);
        let why = failure.cause.to_string();
        assert!(why.contains("did not start"), "{why}");
        assert!(why.contains("too few free descriptors"), "{why}");
        // the commands that did start end with the Sandbox, not before it
        std::fs::write(
            format!("/sys/fs/cgroup/layerfs/{}/cgroup.kill", sandbox.identity()),
            "1",
        )
        .unwrap();
        for thread in running {
            let _ = thread.join();
        }
        let record = sandbox.record().expect("its record");
        let mut stopped = provider
            .reopen_stopped(sandbox.identity(), &record)
            .unwrap();
        stopped.delete().unwrap();
        return;
    }
    if let Some(reason) = namespaces_available() {
        eprintln!("SKIPPED namespaces low descriptors: {reason}");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let mut command = std::process::Command::new(exe);
    command
        .args([
            "--exact",
            "commands::a_command_with_stdin_near_the_stage_descriptor_limit_says_why_it_did_not_start",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("LAYERFS_NAMESPACES_LOW_DESCRIPTORS", "1");
    // SAFETY: the hook runs in the child between fork and exec; it sets a
    // resource limit and an alarm with plain system calls.
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(|| {
            let limit = nix::libc::rlimit {
                rlim_cur: 64,
                rlim_max: 64,
            };
            if nix::libc::setrlimit(nix::libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            nix::libc::alarm(120);
            Ok(())
        });
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "the low-descriptor creator's test failed: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
