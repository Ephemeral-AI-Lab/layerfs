//! Real FUSE mounts with a held working directory, descriptor or dirty
//! mapping. Check immediate lazy detach, stale generation rejection, live
//! siblings and a failed helper followed by an explicit retry.
//!
//! The safety rule of `support/fusectl.rs` binds this file: nothing here
//! writes under `/sys/fs/fuse/connections` or reads another connection.
#![cfg(target_os = "linux")]
use crate::fusectl;
use crate::mounted;
use crate::rig;
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, CommitKnowledge, ControlCode, DetachDisposition, ForcedOutcome,
    MountPhase, MountWork, Reply, Request, TeardownCustody, WorkspaceToken,
};
use mounted::{mount_entry, Harness, COMMAND};
use rig::{bash_in, passed, root, Rig};
use std::{
    fmt::Debug,
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command as Process, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

/// Every bounded readiness or completion observation of the test.
const WAIT: Duration = Duration::from_secs(5);

/// The errnos Linux gives a caller of an aborted connection.
const ABORTED: [&str; 2] = ["ENOTCONN", "ECONNABORTED"];

/// Counts the catchable termination signals it receives, takes the reference
/// its first argument names, then answers one line for each line it is sent:
/// `probe` makes one filesystem call that needs the daemon (a lookup of a
/// name never looked up before, or an `O_DIRECT` read of the held
/// descriptor) and reports its result; `exit` reports the signals seen and
/// leaves with status 0.
const HOLDER: &str = r#"
import errno, os, signal, sys
seen = []
for number in (signal.SIGHUP, signal.SIGINT, signal.SIGQUIT, signal.SIGTERM,
               signal.SIGUSR1, signal.SIGUSR2, signal.SIGALRM):
    signal.signal(number, lambda n, frame: seen.append(n))
mode, mount = sys.argv[1], sys.argv[2]
fd = -1
if mode == "cwd":
    os.chdir(mount)
elif mode == "mapping":
    import mmap
    fd = os.open(os.path.join(mount, "dirty-page"), os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
    os.ftruncate(fd, mmap.PAGESIZE)
    page = mmap.mmap(fd, mmap.PAGESIZE, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
    page[:4] = b"held"
    assert os.pread(fd, 4, 0) == b"held"
    os.close(fd)  # keep the mapping alive without an explicit flush
else:
    fd = os.open(os.path.join(mount, "README.md"), os.O_RDONLY | os.O_DIRECT)
def say(text):
    os.write(1, (text + "\n").encode())
say("held")
probes = 0
while True:
    word = sys.stdin.readline().strip()
    if word == "probe":
        probes += 1
        try:
            if mode == "cwd":
                os.stat("holder-probe-%d" % probes)
                say("ok")
            elif mode == "mapping":
                os.stat(os.path.join(mount, "mapping-probe-%d" % probes))
                say("ok")
            else:
                say("ok %d" % len(os.pread(fd, 4096, 0)))
        except OSError as error:
            say("errno %d %s" % (error.errno, errno.errorcode.get(error.errno, "?")))
    else:
        break
say("signals %d" % len(seen))
sys.exit(0)
"#;

fn within(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "bounded observation expired: {what}"
        );
        thread::sleep(Duration::from_millis(2));
    }
}
/// A bounded description of an original value for an evidence line.
fn brief(value: &impl Debug) -> String {
    let mut text = format!("{value:?}");
    let mut end = text.len().min(700);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}
/// Product expectations that did not hold. Reported after every process is
/// reaped and every mount is gone, so a deviation leaves its whole evidence.
#[derive(Default)]
struct Checks(Vec<String>);
impl Checks {
    fn that(&mut self, holds: bool, what: impl FnOnce() -> String) {
        if !holds {
            let what = what();
            println!("FORCED_DEVIATION {what}");
            self.0.push(what);
        }
    }
    fn done(self, name: &str) {
        assert!(
            self.0.is_empty(),
            "{name}: {} product expectations did not hold: {:#?}",
            self.0.len(),
            self.0
        );
    }
}
/// Never leaves a kernel mount behind: if the test unwinds, one lazy
/// umount(8) launched and reaped by the test detaches what is still there.
struct Mounted(String);
impl Drop for Mounted {
    fn drop(&mut self) {
        if mount_entry(&self.0).is_some() {
            let done = Process::new("umount").arg("-l").arg(&self.0).output();
            println!(
                "FORCED_GUARD lazy umount of {} by the test: {:?}",
                self.0,
                done.map(|output| output.status)
            );
        }
    }
}
/// The child's exit status, or `None` if it has not exited within `wait`.
fn exited(child: &mut Child, wait: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            _ => return None,
        }
    }
}
/// Guard path only: kill, then a bounded reap.
fn reap(child: &mut Child, what: &str) {
    let _ = child.kill();
    if exited(child, Duration::from_secs(3)).is_none() {
        println!(
            "FORCED_GUARD {what} (pid {}) was killed and is not reaped",
            child.id()
        );
    }
}
/// One external process of the command identity, launched by plain exec and
/// registered with nothing. Killed and reaped, bounded, on drop.
struct Proc {
    child: Option<Child>,
    what: String,
}
impl Proc {
    fn start(what: impl Into<String>, mut command: Process, directory: &Path) -> Self {
        let child = command
            .uid(COMMAND)
            .gid(COMMAND)
            .current_dir(directory)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            child: Some(child),
            what: what.into(),
        }
    }

    /// `bash -c` with the given working directory.
    fn bash(what: impl Into<String>, directory: &Path, script: &str) -> Self {
        let mut command = Process::new("bash");
        command.arg("-c").arg(script);
        Self::start(what, command, directory)
    }

    /// Its exit status and whole standard output, or `None` if it has not
    /// exited within `wait`; it then stays owned and is reaped on drop.
    fn wait(&mut self, wait: Duration) -> Option<(ExitStatus, Vec<u8>)> {
        let child = self.child.as_mut().expect("process already collected");
        let status = exited(child, wait)?;
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut output)
            .unwrap();
        self.child = None;
        Some((status, output))
    }
}
impl Drop for Proc {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            reap(&mut child, &self.what);
        }
    }
}
/// One `HOLDER` process. Killed and reaped, bounded, on drop.
struct Holder {
    child: Option<Child>,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
    what: String,
}
impl Holder {
    /// `mode` is `cwd` or `descriptor`. Returns once the reference is held.
    fn spawn(mode: &str, mount: &Path) -> Self {
        let mut child = Process::new("python3")
            .arg("-c")
            .arg(HOLDER)
            .arg(mode)
            .arg(mount)
            .uid(COMMAND)
            .gid(COMMAND)
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        // Ends at the pipe's end of file, which the process's exit or the
        // guard's kill brings; it waits for no other thread.
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut holder = Self {
            child: Some(child),
            input,
            lines,
            what: format!("holder ({mode})"),
        };
        assert_eq!(holder.line(), "held", "{}", holder.what);
        holder
    }
    fn line(&mut self) -> String {
        self.lines
            .recv_timeout(WAIT)
            .unwrap_or_else(|error| panic!("{}: no answer within {WAIT:?}: {error}", self.what))
    }
    /// One line sent, one answer read, bounded.
    fn ask(&mut self, word: &str) -> String {
        writeln!(self.input.as_mut().unwrap(), "{word}").unwrap();
        self.line()
    }
    fn pid(&self) -> u32 {
        self.child.as_ref().unwrap().id()
    }
    fn alive(&mut self) -> bool {
        matches!(self.child.as_mut().unwrap().try_wait(), Ok(None))
    }
    /// Told to leave: its last answer and the status it exited with by itself.
    fn leave(mut self) -> (String, ExitStatus) {
        let last = self.ask("exit");
        drop(self.input.take());
        let mut child = self.child.take().unwrap();
        match exited(&mut child, WAIT) {
            Some(status) => (last, status),
            None => {
                reap(&mut child, &self.what);
                panic!("{}: did not exit when told to", self.what)
            }
        }
    }
}
impl Drop for Holder {
    fn drop(&mut self) {
        drop(self.input.take());
        if let Some(mut child) = self.child.take() {
            reap(&mut child, &self.what);
        }
    }
}
/// The errno name of a `probe` answer that failed.
fn errno(answer: &str) -> Option<&str> {
    let mut words = answer.split(' ');
    (words.next() == Some("errno"))
        .then(|| words.nth(1))
        .flatten()
}

/// This mount namespace's whole mount-table row of `directory`: mount id,
/// parent, device, root, options and filesystem.
fn row(directory: &str) -> Option<String> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    table
        .lines()
        .rev()
        .find(|line| {
            line.split_once(" - ")
                .is_some_and(|(before, _)| before.split(' ').nth(4) == Some(directory))
        })
        .map(str::to_owned)
}
fn work(rig: &Rig, token: WorkspaceToken) -> MountWork {
    rig.harness.status(token).kernel.unwrap().work.unwrap()
}
/// Two consecutive observations with nothing received or admitted and no
/// request completed in between. A readiness wait before one attempt.
fn quiet(rig: &Rig, token: WorkspaceToken) {
    let mut last = None;
    within("connection quiescent", || {
        let now = work(rig, token);
        let settled = now.active == 0 && last == Some(now.completed);
        last = Some(now.completed);
        thread::sleep(Duration::from_millis(10));
        settled
    });
}
/// What one forced unmount ended as.
enum Ended {
    Unmounted(Box<ForcedOutcome>),
    /// Stopped after an effect; the registry keeps the exact owner.
    Retained(Box<TeardownCustody>),
}
/// One forced terminal unmount, attempted once.
fn force(harness: &Harness, token: WorkspaceToken) -> Ended {
    match harness.try_force(token, false) {
        Ok(done) => match &done.reply {
            Reply::ForceUnmounted(closed) => {
                assert_eq!(closed.token, token);
                Ended::Unmounted(Box::new(closed.outcome.clone()))
            }
            other => panic!("forced unmount replied {other:?}"),
        },
        Err(Failure::Retained(custody)) => Ended::Retained(custody),
        Err(other) => panic!("forced unmount: {}", brief(&other)),
    }
}

/// FP-33, held case (#469): an external process holds `mode` (its working
/// directory, or one open descriptor) in the mount; a single `ForceUnmount`
/// aborts the connection and lazily detaches the mount immediately, returning
/// `ForceUnmounted(Detached)` while the holder remains alive (unsignalled)
/// and observes `ENOTCONN` on its next call.
fn held_reference(name: &'static str, label: &str, mode: &str) {
    fusectl::mount();
    let rig = Rig::new(label);
    let ready = if mode == "mapping" {
        rig.mount_writeback(1)
    } else {
        rig.mount(1)
    };
    let _guard = Mounted(ready.directory.clone());
    let token = ready.token;
    let mut checks = Checks::default();
    assert!(ready.receipt.abort_bound, "{:?}", ready.receipt);
    let connection = fusectl::own(&ready);
    let mount = root(&ready).to_owned();
    let mut holder = Holder::spawn(mode, &mount);
    let pid = holder.pid();
    // The mount serves the holder's own call before the teardown.
    let served = holder.ask("probe");
    assert!(
        served == "errno 2 ENOENT" || served.starts_with("ok "),
        "{name}: the holder's call before the teardown: {served}"
    );
    quiet(&rig, token);
    let before = rig.harness.status(token);
    assert_eq!(before.activity, Activity::Idle);
    println!(
        "{name} before: holder_pid={pid} holds={mode} holder_call={served:?} abort_bound={} minor={} own_connection={} phase={:?} epoch={}",
        ready.receipt.abort_bound,
        connection.minor,
        connection.exists(),
        before.kernel.as_ref().unwrap().phase,
        before.epoch
    );

    let outcome = match force(&rig.harness, token) {
        Ended::Unmounted(outcome) => *outcome,
        Ended::Retained(custody) => {
            panic!("{name}: forced unmount retained instead of lazy-detaching: {custody:?}")
        }
    };
    checks.that(
        outcome.facts.abort == AbortDisposition::Written
            && outcome.facts.detach == DetachDisposition::Detached
            && outcome.facts.commit == CommitKnowledge::Absent,
        || format!("{name}: unexpected forced facts: {:?}", outcome.facts),
    );
    // The mount is immediately gone from `/proc/self/mountinfo` and routing,
    // even while the external holder is still running.
    checks.that(mount_entry(&ready.directory).is_none(), || {
        format!(
            "{name}: mount row survived lazy detach: {:?}",
            row(&ready.directory)
        )
    });
    checks.that(
        matches!(
            rig.harness.service.execute_control(&Request::Status(token)),
            Err(Failure::Rejected(ControlCode::Missing, _))
        ),
        || format!("{name}: token stayed in registry after ForceUnmounted"),
    );
    // The mapping probe uses an absolute path. Held descriptors and working
    // directories still refer to the aborted connection.
    let alive = holder.alive();
    let refused = holder.ask("probe");
    checks.that(alive, || format!("{name}: the holder did not survive"));
    if mode == "mapping" {
        assert_eq!(errno(&refused), Some("ENOENT"));
    } else {
        checks.that(
            errno(&refused).is_some_and(|errno| ABORTED.contains(&errno)),
            || format!("{name}: unexpected answer after abort: {refused:?}, expected {ABORTED:?}"),
        );
    }
    // The holder leaves by itself; nothing signalled it.
    let (signals, exit) = holder.leave();
    checks.that(
        exit.code() == Some(0) && exit.signal().is_none() && signals == "signals 0",
        || format!("{name}: the holder ended {exit:?} after {signals:?}"),
    );
    within("own connection directory removed", || !connection.exists());
    println!(
        "{name} after_force: abort={:?} detach={:?} mount_row=None holder_alive={alive} holder_call={refused:?} holder_exit={:?} {signals:?}",
        outcome.facts.abort,
        outcome.facts.detach,
        exit.code(),
    );
    if mode == "mapping" {
        let replacement = rig.mount_writeback(1);
        let _replacement_guard = Mounted(replacement.directory.clone());
        assert_eq!(replacement.token.workspace, token.workspace);
        assert_ne!(replacement.token.namespace, token.namespace);
        assert!(matches!(
            rig.harness.try_force(token, false),
            Err(Failure::Rejected(ControlCode::Invalid, _))
        ));
        passed(
            &bash_in(
                COMMAND,
                root(&replacement),
                "test ! -e dirty-page && printf new >dirty-page && test \"$(cat dirty-page)\" = new",
            ),
            "the replacement accepts fresh writes and inherits no discarded page",
        );
        rig.harness.unmount(&replacement);
    }
    rig.finish();
    checks.done(name);
}

#[test]
fn fp33_a_held_working_directory_force_unmounts_in_one_shot() {
    held_reference("FP-33 cwd", "fp33-cwd", "cwd");
}

#[test]
fn a_dirty_shared_mapping_cannot_follow_remount_after_lazy_detach() {
    held_reference("470 mapping", "force-mapping", "mapping");
}

#[test]
fn fp33_a_held_descriptor_force_unmounts_in_one_shot() {
    held_reference("FP-33 descriptor", "fp33-descriptor", "descriptor");
}

fn process_thread_count() -> usize {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .expect("Threads count in /proc/self/status")
}

/// 50 rounds of mount + held open descriptor + force unmount leave no leaked
/// mount rows, overlay files or threads. Holding an open descriptor exercises
/// the single-path lazy detach (on base `4efc6f757` plain detach returned
/// `Retained(Detach)`).
#[test]
fn mount_cycle_50_rounds_leaves_no_thread_leak() {
    fusectl::mount();
    let rig = Rig::new("force-cycle-50");
    // Warm up one cycle so lazy globals (pools/reclaimers) reach steady state.
    {
        let warm = rig.mount(1);
        assert!(matches!(
            force(&rig.harness, warm.token),
            Ended::Unmounted(_)
        ));
    }
    let baseline = process_thread_count();
    for round in 2..52u8 {
        let ready = rig.mount(round);
        let dir = ready.directory.clone();
        let file_path = Path::new(&dir).join("probe.txt");
        fs::write(&file_path, b"x").unwrap();
        let held = fs::File::open(&file_path).unwrap();
        match force(&rig.harness, ready.token) {
            Ended::Unmounted(outcome) => {
                assert_eq!(outcome.facts.detach, DetachDisposition::Detached);
            }
            Ended::Retained(custody) => panic!("round {round} retained: {custody:?}"),
        }
        assert!(
            mount_entry(&dir).is_none(),
            "round {round} left mount row at {dir}"
        );
        assert!(
            matches!(
                rig.harness
                    .service
                    .execute_control(&Request::Status(ready.token)),
                Err(Failure::Rejected(ControlCode::Missing, _))
            ),
            "round {round} left registry entry for token"
        );
        drop(held);
        assert!(
            !Path::new(&dir).exists(),
            "round {round} left mount directory {dir}"
        );
    }
    within(
        "thread count returned to baseline after 50 force cycles",
        || process_thread_count() <= baseline + 1,
    );
    rig.finish();
}

/// When `ForceUnmount` aborts and stops the FUSE session yet lazy detach leaves
/// the mount in `/proc/self/mountinfo` (`unmount:still_mounted`), `Status` must
/// report `broken: Some(...)` rather than healthy `Ready`/`Idle`/`broken=null`,
/// ordinary non-discard `Unmount` must refuse with `workspace:broken`, and a
/// subsequent `ForceUnmount` must still be admitted and detach cleanly.
#[test]
fn still_mounted_marks_aborted_session_broken_and_allows_force_retry() {
    let fixture = crate::installed::Fixture::built("still-mounted-broken", |source| {
        fs::write(source.join("a.txt"), b"hello-world").unwrap();
        1
    });
    let store = layerfs_daemon::bootstrap::open_store(
        fixture.config.clone(),
        crate::installed::BINDING,
        crate::installed::CURSOR,
        4,
        2 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();

    let bin_dir = fixture.directory.join("helper-bin");
    fs::create_dir(&bin_dir).unwrap();
    let marker = fixture.directory.join("fail-detach.flag");
    let helper = bin_dir.join("fusermount3");
    let script = format!(
        "#!/bin/sh\nif [ -e \"{}\" ]; then\n  for a in \"$@\"; do\n    if [ \"$a\" = \"-uz\" ] || [ \"$a\" = \"-u\" ]; then\n      echo \"fusermount3: simulated detach failure\" >&2\n      exit 1\n    fi\n  done\nfi\nexec /usr/bin/fusermount3 \"$@\"\n",
        marker.display()
    );
    fs::write(&helper, script).unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{}", bin_dir.display(), orig_path));

    let harness = Harness::with_mounting(
        store.clone(),
        &fixture.directory,
        fixture.branch,
        (
            nix::unistd::Uid::effective().as_raw(),
            nix::unistd::Gid::effective().as_raw(),
        ),
        layerfs_fuse::mount::Mounting::User,
    );
    let ready = harness.mount(2);
    let token = ready.token;
    let dir = PathBuf::from(&ready.directory);
    let before_read = fs::read(dir.join("a.txt"));
    fs::write(&marker, b"1").unwrap();

    let revoke = || {
        let done = harness
            .service
            .execute_control(&Request::RevokeForUnmount(token))
            .unwrap();
        let Reply::Revoked(generation, ticket) = done.reply else {
            panic!("expected a detach ticket");
        };
        assert_eq!(generation, token);
        ticket
    };
    let detach = |ticket| {
        harness
            .service
            .execute_control(&Request::DetachRevoked(token, ticket))
    };
    let first_ticket = revoke();
    let first_force = detach(first_ticket);
    // Allow subsequent helper calls to succeed before inspecting and cleaning up.
    fs::remove_file(&marker).unwrap();

    let status_after = harness
        .service
        .execute_control(&Request::Status(token))
        .ok()
        .and_then(|s| match s.reply {
            Reply::Status(st) => Some(st),
            _ => None,
        });
    let normal_after = harness.service.execute_control(&Request::Unmount(
        layerfs_protocol::daemon::UnmountControl {
            token,
            discard: false,
        },
    ));
    assert!(harness.service.operation(token).is_err());
    let retry_ticket = revoke();
    assert_ne!(first_ticket, retry_ticket);
    assert!(detach(first_ticket).is_err());
    assert!(mount_entry(&ready.directory).is_some());
    let retry_force = detach(retry_ticket);
    if retry_force.is_ok() {
        within("retry cleanup finished", || {
            harness.service.workspaces() == Some(0)
        });
    }
    if mount_entry(&ready.directory).is_some() {
        let _ = Process::new("/usr/bin/fusermount3")
            .args(["-uz", "--"])
            .arg(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    std::env::set_var("PATH", &orig_path);
    let mount_gone = mount_entry(&ready.directory).is_none();
    let dir_exists = dir.exists();
    if harness.service.workspaces() == Some(0) {
        harness.stop();
    } else {
        harness.stop_retained();
    }
    drop(store);
    fixture.cleanup();

    assert_eq!(before_read.as_deref().ok(), Some(&b"hello-world"[..]));
    match first_force {
        Err(Failure::Kernel(k)) => {
            assert_eq!(k.code, ControlCode::Failed, "{k:?}");
            assert_eq!(k.phase, "unmount:still_mounted", "{k:?}");
        }
        other => panic!("expected unmount:still_mounted refusal, got {other:?}"),
    }
    let st = status_after.expect("Status after still_mounted");
    let broken = st
        .broken
        .as_deref()
        .expect("aborted still_mounted session must report broken in Status");
    assert_eq!(broken, layerfs_protocol::daemon::DETACH_RETRYABLE);
    match normal_after {
        Err(Failure::Kernel(k)) => {
            assert_eq!(k.code, ControlCode::Failed, "{k:?}");
            assert_eq!(k.phase, "workspace:broken", "{k:?}");
        }
        other => panic!("expected workspace:broken on ordinary unmount, got {other:?}"),
    }
    assert!(
        retry_force.is_ok(),
        "subsequent --force must still succeed: {retry_force:?}"
    );
    assert!(mount_gone, "mount row must be gone after retry --force");
    assert!(
        !dir_exists,
        "mount directory must be removed after retry --force"
    );
}

/// FP-22-FS, in this container's single mount namespace: a reference in A
/// gives the truthful normal Busy on A and never holds sibling B; Force on A
/// aborts and lazily detaches A immediately, leaving the holder alive and B serving.
#[test]
fn fp22_a_reference_in_a_never_holds_b_and_force_on_a_signals_no_process() {
    let name = "FP-22-FS";
    fusectl::mount();
    let rig = Rig::new("fp22");
    let a = rig.mount(1);
    let b = rig.mount(2);
    let _guards = [Mounted(a.directory.clone()), Mounted(b.directory.clone())];
    let mut checks = Checks::default();
    assert!(a.receipt.abort_bound && b.receipt.abort_bound);
    let (on_a, on_b) = (fusectl::own(&a), fusectl::own(&b));
    assert_ne!(on_a.minor, on_b.minor, "two connections");
    for (ready, bytes) in [(&a, "a"), (&b, "b")] {
        passed(
            &bash_in(
                COMMAND,
                root(ready),
                &format!("printf '{bytes}\\n' > own.txt"),
            ),
            "before the holder",
        );
    }
    let mut holder = Holder::spawn("cwd", root(&a));
    assert_eq!(holder.ask("probe"), "errno 2 ENOENT");
    quiet(&rig, a.token);
    quiet(&rig, b.token);
    let b_row = row(&b.directory).expect("B's mount row");

    // Normal Unmount of A: the kernel's reversible answer, nothing else.
    let busy = match rig.harness.try_unmount(a.token) {
        Err(Failure::Kernel(refusal)) => (refusal.code, refusal.phase),
        other => panic!("{name}: Unmount of A beside its holder: {}", brief(&other)),
    };
    let probed = rig.harness.status(a.token);
    let served = holder.ask("probe");
    checks.that(
        busy == (ControlCode::Busy, "unmount:kernel")
            && probed.kernel.as_ref().map(|kernel| kernel.phase) == Some(MountPhase::Ready)
            && probed.activity == Activity::Idle
            && served == "errno 2 ENOENT",
        || {
            format!(
                "{name}: normal Unmount of A: {busy:?}, then phase {:?}, activity {:?}, holder call {served:?}",
                probed.kernel.as_ref().map(|kernel| kernel.phase),
                probed.activity
            )
        },
    );

    let b_before = work(&rig, b.token);
    let outcome = match force(&rig.harness, a.token) {
        Ended::Unmounted(outcome) => *outcome,
        Ended::Retained(custody) => panic!("{name}: A retained: {custody:?}"),
    };
    checks.that(
        outcome.facts.abort == AbortDisposition::Written
            && outcome.facts.detach == DetachDisposition::Detached,
        || format!("{name}: A forced facts: {:?}", outcome.facts),
    );
    let alive = holder.alive();
    let refused = holder.ask("probe");
    checks.that(
        alive && errno(&refused).is_some_and(|errno| ABORTED.contains(&errno)),
        || format!("{name}: the holder after Force on A: alive={alive}, call {refused:?}"),
    );
    checks.that(mount_entry(&a.directory).is_none(), || {
        format!("{name}: A's mount row survived lazy detach")
    });

    // B is another connection: untouched by A's abort, still serving an
    // ordinary process, and its normal unmount succeeds beside A's holder.
    let mut writer = Proc::bash(
        "write on B after Force on A",
        root(&b),
        "set -eu; printf 'after\\n' >> own.txt; cat own.txt",
    );
    let wrote = writer.wait(WAIT);
    let b_after = work(&rig, b.token);
    let b_status = rig.harness.status(b.token);
    checks.that(
        wrote
            .as_ref()
            .is_some_and(|(status, output)| status.success() && output == b"b\nafter\n")
            && b_after.completed > b_before.completed
            && b_after.terminal == 0
            && b_status.kernel.as_ref().map(|kernel| kernel.phase) == Some(MountPhase::Ready)
            && row(&b.directory).as_deref() == Some(b_row.as_str())
            && on_b.exists(),
        || {
            format!(
                "{name}: B after Force on A: write {wrote:?}, {b_before:?} -> {b_after:?}, phase {:?}",
                b_status.kernel.as_ref().map(|kernel| kernel.phase)
            )
        },
    );
    assert_eq!(fs::read(root(&b).join("own.txt")).unwrap(), b"b\nafter\n");
    drop(writer);
    let receipt = rig.unmount(&b);
    let still = holder.alive();
    checks.that(
        receipt.contains("Drained") && still && mount_entry(&a.directory).is_none(),
        || format!("{name}: after B's unmount: holder alive={still}, {receipt}"),
    );

    let (signals, exit) = holder.leave();
    checks.that(
        exit.code() == Some(0) && exit.signal().is_none() && signals == "signals 0",
        || format!("{name}: the holder ended {exit:?} after {signals:?}"),
    );
    within("A connection directory removed", || !on_a.exists());
    rig.finish();
    checks.done(name);
}
