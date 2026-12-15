//! `workspace.exec` output while the command runs (#1193), on the local
//! route (host mode: the `process` backend in this process, `macos-host`
//! on macOS). With `stream: true` each output event `{ stream, bytes }`
//! reaches the call's event sink while the command still runs; every byte
//! comes once, in order within its stream, past the 1 MiB inline window
//! too, and the answer is the same as without it. Without `stream` the
//! output events come only after the command ends, as before.
//!
//! No timing threshold decides liveness: each command waits on a gate
//! file in its Workspace after its first output, and the sink records
//! whether the gate was still there when each event came. Only the test
//! removes the gate: once the sink has seen the first output (live), or at
//! a fallback deadline, so a command whose output is not delivered live
//! still ends and the test fails instead of hanging. Needs the daemon of
//! the build folder `LAYERFS_BUILD` names; without it, NOT_RUN.
#![cfg(feature = "machine")]
use layerfs_api::home;
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// When the test removes a gate whose first output never came live.
const FALLBACK: Duration = Duration::from_secs(20);
/// How long the gate stays after the first output came, so the call's
/// answer is at least this much later than that output.
const HOLD: Duration = Duration::from_millis(1500);
/// The gate's name in the Workspace.
const GATE: &str = ".gate-1193";
/// The commands wait on the gate after their first output.
const WAIT: &str = "while [ -e .gate-1193 ]; do sleep 0.05; done";

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-live-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn args(pairs: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        pairs
            .iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    )
}

fn ok(home: &Path, name: &str, pairs: &[(&str, SdkValue)]) -> SdkValue {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        args(pairs),
        &mut |_| {},
    )
    .unwrap_or_else(|e| panic!("{name}: {} {}", e.code, e.message))
}

/// Unmounts what the test left mounted, drops its home and source, and
/// kills any host daemon left under `--config <home>/`.
struct Cleanup {
    home: PathBuf,
    source: PathBuf,
    ws: Option<String>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(ws) = self.ws.take() {
            let _ = layerfs_api::call(
                Some(crate::root::root_of(&self.home)),
                "workspace.unmount",
                args(&[
                    ("workspace", t(&ws)),
                    ("discard", SdkValue::Bool(true)),
                    ("force", SdkValue::Bool(true)),
                ]),
                &mut |_| {},
            );
        }
        layerfs_api::close_idle(Duration::ZERO);
        let needle = format!("--config {}/", self.home.display());
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-axww", "-o", "pid=,command="])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.contains("layerfs-daemon") && line.contains(&needle) {
                    if let Some(pid) = line.split_whitespace().next() {
                        let _ = std::process::Command::new("kill")
                            .args(["-s", "KILL", pid])
                            .status();
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.source);
    }
}

/// The daemon of the build folder `LAYERFS_BUILD` names; not the empty
/// stand-in another test of this binary may have named there.
fn daemon_path() -> Option<PathBuf> {
    let path = PathBuf::from(crate::live_daemon()?);
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
        .then_some(path)
}

#[cfg(target_os = "linux")]
fn has_fusermount3() -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join("fusermount3").is_file())
    })
}

#[cfg(not(target_os = "linux"))]
fn has_fusermount3() -> bool {
    true
}

#[cfg(target_os = "linux")]
fn fuse_unopenable() -> Option<String> {
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse");
    opened.err().map(|error| error.to_string())
}

#[cfg(not(target_os = "linux"))]
fn fuse_unopenable() -> Option<String> {
    None
}

/// Why this run cannot mount on this host, or None when it can.
fn not_run() -> Option<String> {
    if cfg!(target_os = "linux") && nix::unistd::Uid::effective().is_root() {
        return Some("workspace.mount --host refuses root".into());
    }
    if !has_fusermount3() {
        return Some("fusermount3 is not installed for unprivileged host FUSE mounts".into());
    }
    if let Some(why) = fuse_unopenable() {
        return Some(format!("this user cannot open /dev/fuse: {why}"));
    }
    if daemon_path().is_none() {
        return Some("LAYERFS_BUILD names no build folder with a layerfs-daemon".into());
    }
    None
}

/// A home with project `shop/api` and its Branch `dev` mounted in host
/// mode: the cleanup, the home, the Workspace and its path on this host.
fn mounted(tag: &str) -> (Cleanup, PathBuf, String, PathBuf) {
    let home = tempdir(&format!("{tag}-home"));
    let source = tempdir(&format!("{tag}-src"));
    std::fs::write(source.join("README.md"), "hello\n").unwrap();
    let mut cleanup = Cleanup {
        home: home.clone(),
        source: source.clone(),
        ws: None,
    };
    home::open(&home).unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    let folder = source.display().to_string();
    let init = [("project", t("shop/api")), ("folder", t(&folder))];
    ok(&home, "project.init", &init);
    let fork = [
        ("project", t("shop/api")),
        ("name", t("dev")),
        ("from", t("main")),
    ];
    ok(&home, "branch.fork", &fork);
    let mount = [
        ("project", t("shop/api")),
        ("host", SdkValue::Bool(true)),
        ("branch", t("dev")),
        ("name", t(tag)),
    ];
    let mounted = ok(&home, "workspace.mount", &mount);
    let ws = mounted.get_text("workspace").unwrap().to_owned();
    let path = PathBuf::from(mounted.get_text("path").unwrap());
    cleanup.ws = Some(ws.clone());
    (cleanup, home, ws, path)
}

/// Unmounts the Workspace (discarding its changes) before the test's
/// assertions, so a failed one leaves nothing mounted.
fn unmount(cleanup: &mut Cleanup) {
    let ws = cleanup.ws.take().unwrap();
    let unmount = [("workspace", t(&ws)), ("discard", SdkValue::Bool(true))];
    ok(&cleanup.home, "workspace.unmount", &unmount);
}

/// A gate file the command waits on. A thread of its own removes it:
/// [`HOLD`] after [`Gate::release`], or at `fallback` when nothing released
/// it (or the gate was dropped).
struct Gate {
    path: PathBuf,
    tell: Option<Sender<()>>,
    remover: Option<JoinHandle<bool>>,
}

impl Gate {
    fn new(path: PathBuf, fallback: Duration) -> Self {
        std::fs::write(&path, b"").unwrap();
        let (tell, told) = channel::<()>();
        let removed = path.clone();
        let remover = std::thread::spawn(move || {
            let released = told.recv_timeout(fallback).is_ok();
            if released {
                std::thread::sleep(HOLD);
            }
            let _ = std::fs::remove_file(&removed);
            released
        });
        Self {
            path,
            tell: Some(tell),
            remover: Some(remover),
        }
    }

    /// Whether the command still waits on it.
    fn shut(&self) -> bool {
        self.path.exists()
    }

    /// Lets the command go on, [`HOLD`] from now.
    fn release(&mut self) {
        if let Some(tell) = self.tell.take() {
            let _ = tell.send(());
        }
    }

    /// Whether [`Gate::release`] removed it, not the fallback; it is gone
    /// once this returns.
    fn released(mut self) -> bool {
        self.remover.take().unwrap().join().unwrap()
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.tell.take();
        if let Some(remover) = self.remover.take() {
            let _ = remover.join();
        }
    }
}

/// One output event as the sink got it: its stream, its bytes, whether
/// the gate was still there, and when it came.
struct Output {
    stream: String,
    bytes: Vec<u8>,
    shut: bool,
    at: Instant,
}

/// What one `workspace.exec` sent and answered: its output events in
/// order, any event that looked like output but was not well formed, the
/// answer and when it came.
struct Ran {
    outputs: Vec<Output>,
    malformed: Vec<String>,
    answer: SdkValue,
    answered: Instant,
}

impl Ran {
    /// Every byte of `stream`'s events, in order.
    fn joined(&self, stream: &str) -> Vec<u8> {
        (self.outputs.iter())
            .filter(|output| output.stream == stream)
            .flat_map(|output| output.bytes.iter().copied())
            .collect()
    }

    /// The first event of `stream`.
    fn first(&self, stream: &str) -> Option<&Output> {
        self.outputs.iter().find(|output| output.stream == stream)
    }
}

/// Runs `command` in `ws` with `extra` arguments, recording each output
/// event; `go` is asked after each one with the bytes so far of stdout and
/// stderr, and the first time it says yes the gate is released.
fn run(
    home: &Path,
    ws: &str,
    command: &str,
    extra: &[(&str, SdkValue)],
    gate: &mut Gate,
    go: impl Fn(&[u8], &[u8]) -> bool,
) -> Ran {
    let mut outputs: Vec<Output> = Vec::new();
    let mut malformed = Vec::new();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut pairs = vec![("workspace", t(ws)), ("command", t(command))];
    pairs.extend(extra.iter().cloned());
    let answer = layerfs_api::call(
        Some(crate::root::root_of(home)),
        "workspace.exec",
        args(&pairs),
        &mut |event| {
            let at = Instant::now();
            let shut = gate.shut();
            let Some(stream) = event.get_text("stream") else {
                return;
            };
            let bytes = match event.get("bytes") {
                Some(SdkValue::Bytes(bytes)) => bytes.clone(),
                Some(SdkValue::Text(text)) => text.as_bytes().to_vec(),
                _ => return malformed.push(format!("{event:?}")),
            };
            match stream {
                "stdout" => out.extend_from_slice(&bytes),
                "stderr" => err.extend_from_slice(&bytes),
                _ => return malformed.push(format!("{event:?}")),
            }
            let stream = stream.to_owned();
            outputs.push(Output {
                stream,
                bytes,
                shut,
                at,
            });
            if go(&out, &err) {
                gate.release();
            }
        },
    );
    let answered = Instant::now();
    let answer = answer.unwrap_or_else(|e| panic!("workspace.exec: {} {}", e.code, e.message));
    Ran {
        outputs,
        malformed,
        answer,
        answered,
    }
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|window| window == part)
}

/// Lines `<prefix>1` to `<prefix><count>`, as the commands' awk prints them.
fn lines(prefix: &str, count: u32) -> Vec<u8> {
    (1..=count)
        .flat_map(|i| format!("{prefix}{i}\n").into_bytes())
        .collect()
}

#[test]
fn exec_stream_delivers_output_while_the_command_runs() {
    if let Some(why) = not_run() {
        eprintln!("NOT_RUN: {why}");
        return;
    }
    let (mut cleanup, home, ws, path) = mounted("early");
    let mut gate = Gate::new(path.join(GATE), FALLBACK);
    let command = format!("printf early; printf eearly >&2; {WAIT}; printf late; printf elate >&2");
    let stream = [("stream", SdkValue::Bool(true))];
    let ran = run(&home, &ws, &command, &stream, &mut gate, |out, err| {
        contains(out, b"early") && contains(err, b"eearly")
    });
    let released = gate.released();
    unmount(&mut cleanup);

    // the answer is today's, whole
    let answer = &ran.answer;
    assert_eq!(answer.get_int("exit_code"), Some(0), "{answer:?}");
    assert_eq!(answer.get_text("stdout"), Some("earlylate"), "{answer:?}");
    assert_eq!(answer.get_text("stderr"), Some("eearlyelate"), "{answer:?}");
    // every byte once, in order within its stream
    assert!(ran.malformed.is_empty(), "{:?}", ran.malformed);
    let out = String::from_utf8_lossy(&ran.joined("stdout")).into_owned();
    let err = String::from_utf8_lossy(&ran.joined("stderr")).into_owned();
    assert_eq!(out, "earlylate", "stdout events");
    assert_eq!(err, "eearlyelate", "stderr events");
    // live: the first output of each stream came while the command still
    // waited on the gate, and so the gate was released by its arrival,
    // not by the fallback
    let first = |stream: &str| ran.first(stream).unwrap();
    let shut: Vec<(&str, bool)> = ["stdout", "stderr"]
        .into_iter()
        .map(|stream| (stream, first(stream).shut))
        .collect();
    assert_eq!(
        shut,
        [("stdout", true), ("stderr", true)],
        "each stream's first output event must arrive while the command runs \
         (true: the command still waited on its gate); false means it came only \
         after the command was let go at the {FALLBACK:?} fallback"
    );
    assert!(
        released,
        "the gate was removed by the fallback, not by live output"
    );
    let ahead = ran.answered.duration_since(first("stdout").at);
    assert!(
        ahead >= Duration::from_secs(1),
        "the first stdout event came only {ahead:?} before the answer"
    );
    // the output written after the gate came after it was removed
    let late = (ran.outputs.iter())
        .filter(|output| contains(&output.bytes, b"late"))
        .all(|output| !output.shut);
    assert!(
        late,
        "an event holding output written after the gate came before it was removed"
    );
}

#[test]
fn exec_stream_sends_every_byte_once_past_the_inline_window() {
    if let Some(why) = not_run() {
        eprintln!("NOT_RUN: {why}");
        return;
    }
    let (mut cleanup, home, ws, path) = mounted("spill");
    let mut gate = Gate::new(path.join(GATE), FALLBACK);
    // about 3.4 MB on stdout, past the 1 MiB window; 228 KB on stderr
    let (out_lines, err_lines) = (500_000, 30_000);
    let command = format!(
        "awk 'BEGIN{{for(i=1;i<={out_lines};i++)print i}}'; \
         awk 'BEGIN{{for(i=1;i<={err_lines};i++)print \"e\" i}}' >&2; {WAIT}"
    );
    let extra = [
        ("stream", SdkValue::Bool(true)),
        ("detail", SdkValue::Bool(true)),
    ];
    let ran = run(&home, &ws, &command, &extra, &mut gate, |out, err| {
        !out.is_empty() && !err.is_empty()
    });
    let released = gate.released();
    // the spilled stream's file goes with the unmount: read it first
    let answer = ran.answer.clone();
    let file = answer.get_text("stdout_file").map(PathBuf::from);
    let filed = file.as_ref().map(std::fs::read);
    unmount(&mut cleanup);

    let (out, err) = (lines("", out_lines), lines("e", err_lines));
    let inline = layerfs_sandbox::exec::output::INLINE;
    assert!(out.len() > 3 * inline && err.len() < inline);
    // the answer is today's: stdout's tail and its file, stderr whole
    assert_eq!(answer.get_int("exit_code"), Some(0), "exit_code");
    let tail = &out[out.len() - inline..];
    assert!(
        answer.get_text("stdout") == Some(std::str::from_utf8(tail).unwrap()),
        "stdout is not the last 1 MiB of the output"
    );
    assert_eq!(answer.get_int("stdout_bytes"), Some(out.len() as i64));
    match filed {
        Some(Ok(bytes)) => assert!(bytes == out, "the stdout file does not hold the output"),
        other => panic!("no readable stdout file {file:?}: {other:?}"),
    }
    assert!(answer.get_text("stderr") == Some(std::str::from_utf8(&err).unwrap()));
    assert_eq!(answer.get("stderr_file"), Some(&SdkValue::Null));
    assert_eq!(answer.get_int("stderr_bytes"), Some(err.len() as i64));
    // every byte exactly once, in order within its stream
    assert!(ran.malformed.is_empty(), "{:?}", ran.malformed);
    let (got_out, got_err) = (ran.joined("stdout"), ran.joined("stderr"));
    assert_eq!(got_out.len(), out.len(), "stdout event bytes");
    assert!(
        got_out == out,
        "the stdout events are not the output in order"
    );
    assert_eq!(got_err.len(), err.len(), "stderr event bytes");
    assert!(
        got_err == err,
        "the stderr events are not the output in order"
    );
    // live: output came while the command still waited on its gate
    let shut: Vec<(&str, bool)> = ["stdout", "stderr"]
        .into_iter()
        .map(|stream| (stream, ran.first(stream).unwrap().shut))
        .collect();
    assert_eq!(
        shut,
        [("stdout", true), ("stderr", true)],
        "each stream's first output event must arrive while the command runs \
         (true: the command still waited on its gate)"
    );
    assert!(
        released,
        "the gate was removed by the fallback, not by live output"
    );
}

#[test]
fn exec_without_stream_sends_output_only_after_the_command_ends() {
    if let Some(why) = not_run() {
        eprintln!("NOT_RUN: {why}");
        return;
    }
    let (mut cleanup, home, ws, path) = mounted("after");
    // nothing releases this gate early: the command ends after HOLD
    let mut gate = Gate::new(path.join(GATE), HOLD);
    let command = format!("printf early; printf eearly >&2; {WAIT}; printf late; printf elate >&2");
    let ran = run(&home, &ws, &command, &[], &mut gate, |_, _| false);
    let released = gate.released();
    unmount(&mut cleanup);

    let answer = &ran.answer;
    assert!(!released);
    assert_eq!(answer.get_int("exit_code"), Some(0), "{answer:?}");
    assert_eq!(answer.get_text("stdout"), Some("earlylate"), "{answer:?}");
    assert_eq!(answer.get_text("stderr"), Some("eearlyelate"), "{answer:?}");
    // the output still comes as events, once, but only after the command
    assert!(ran.malformed.is_empty(), "{:?}", ran.malformed);
    let out = String::from_utf8_lossy(&ran.joined("stdout")).into_owned();
    let err = String::from_utf8_lossy(&ran.joined("stderr")).into_owned();
    assert_eq!(out, "earlylate", "stdout events");
    assert_eq!(err, "eearlyelate", "stderr events");
    let live: Vec<&str> = (ran.outputs.iter())
        .filter(|output| output.shut)
        .map(|output| output.stream.as_str())
        .collect();
    assert!(
        live.is_empty(),
        "without stream no output event may arrive while the command runs: {live:?}"
    );
}
