//! `layerfs workspace exec --stream` writes the command's output to this
//! process's stdout and stderr while the command runs (#1193), not only
//! after it ends. The command prints a line on each stream, then waits on
//! a gate file in its Workspace; the test reads the CLI's streams and
//! removes the gate once both lines came (live), or at a fallback deadline
//! (not live: the test then fails instead of hanging). No timing threshold
//! decides it: a line read while the gate was still there was written
//! while the command ran. Host mode on macOS (`macos-host`, in the CLI's
//! process), with the daemon of the build folder LAYERFS_BUILD names;
//! without it, NOT_RUN.
#![cfg(target_os = "macos")]
use crate::common::{bare_layerfs, tempdir};
use layerfs_api::home;
use layerfs_protocol::sdk::SdkValue;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// When the test removes a gate whose lines never came live.
const FALLBACK: Duration = Duration::from_secs(20);
/// A run that outlasts this after the gate is gone is a hang.
const DEADLINE: Duration = Duration::from_secs(60);

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn ok(home: &Path, name: &str, pairs: &[(&str, SdkValue)]) -> SdkValue {
    let args = SdkValue::Map(
        pairs
            .iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .unwrap_or_else(|e| panic!("{name}: {} {}", e.code, e.message))
}

/// Unmounts what is left mounted and drops the home and source, killing
/// any host daemon left under `--config <home>/`.
struct Cleanup {
    home: PathBuf,
    source: PathBuf,
    ws: Option<String>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(ws) = self.ws.take() {
            let args = SdkValue::map([
                ("workspace", t(&ws)),
                ("discard", SdkValue::Bool(true)),
                ("force", SdkValue::Bool(true)),
            ]);
            let root = crate::root::root_of(&self.home);
            let _ = layerfs_api::call(Some(root), "workspace.unmount", args, &mut |_| {});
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

/// One read of the CLI's stream `stream`, and whether the gate was still
/// there when it came; `None` bytes: the stream ended.
type Read1 = (&'static str, Option<Vec<u8>>, bool);

/// Reads `from` to its end on a thread of its own, sending each read.
fn reader(
    stream: &'static str,
    mut from: impl Read + Send + 'static,
    gate: PathBuf,
    to: Sender<Read1>,
) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match from.read(&mut buffer) {
                Ok(0) | Err(_) => {
                    let _ = to.send((stream, None, false));
                    return;
                }
                Ok(n) => {
                    let shut = gate.exists();
                    let _ = to.send((stream, Some(buffer[..n].to_vec()), shut));
                }
            }
        }
    });
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|window| window == part)
}

#[test]
fn exec_stream_writes_output_while_the_command_runs() {
    let Some(build) = std::env::var_os("LAYERFS_BUILD") else {
        eprintln!("NOT_RUN: LAYERFS_BUILD unset");
        return;
    };
    let daemon = Path::new(&build).join("bin").join("layerfs-daemon");
    if !daemon.metadata().is_ok_and(|meta| meta.len() > 0) {
        eprintln!("NOT_RUN: LAYERFS_BUILD names no build folder with a layerfs-daemon");
        return;
    }
    let home = tempdir("stream-live-home");
    let source = tempdir("stream-live-src");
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
        ("name", t("live")),
    ];
    let mounted = ok(&home, "workspace.mount", &mount);
    let ws = mounted.get_text("workspace").unwrap().to_owned();
    cleanup.ws = Some(ws.clone());
    let gate = PathBuf::from(mounted.get_text("path").unwrap()).join(".gate-1193");
    std::fs::write(&gate, b"").unwrap();

    let command = "echo early; echo eearly >&2; \
                   while [ -e .gate-1193 ]; do sleep 0.05; done; echo late; echo elate >&2";
    let mut child = bare_layerfs(&home, &["workspace", "exec", &ws, command, "--stream"])
        .env("LAYERFS_CALLER", "exec-stream-live")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (to, reads) = channel();
    reader(
        "stdout",
        child.stdout.take().unwrap(),
        gate.clone(),
        to.clone(),
    );
    reader("stderr", child.stderr.take().unwrap(), gate.clone(), to);

    // read until both first lines came, or the fallback
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut first_shut: Vec<(&str, bool)> = Vec::new();
    let mut ended = 0;
    let fallback = Instant::now() + FALLBACK;
    let mut take = |read: Read1, out: &mut Vec<u8>, err: &mut Vec<u8>, ended: &mut i32| {
        let (stream, bytes, shut) = read;
        let first = !first_shut.iter().any(|(seen, _)| *seen == stream);
        match (stream, bytes) {
            (_, None) => *ended += 1,
            (stream, Some(bytes)) => {
                if first {
                    first_shut.push((stream, shut));
                }
                match stream {
                    "stdout" => out.extend_from_slice(&bytes),
                    _ => err.extend_from_slice(&bytes),
                }
            }
        }
    };
    while ended < 2 && !(contains(&out, b"early\n") && contains(&err, b"eearly\n")) {
        let left = fallback.saturating_duration_since(Instant::now());
        match reads.recv_timeout(left) {
            Ok(read) => take(read, &mut out, &mut err, &mut ended),
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // both first lines came before the fallback: the loop ended on them
    let released = contains(&out, b"early\n") && contains(&err, b"eearly\n");
    let _ = std::fs::remove_file(&gate);
    // the rest, to the streams' end and the CLI's exit
    let until = Instant::now() + DEADLINE;
    while ended < 2 {
        let left = until.saturating_duration_since(Instant::now());
        match reads.recv_timeout(left) {
            Ok(read) => take(read, &mut out, &mut err, &mut ended),
            Err(_) => break,
        }
    }
    let mut hung = false;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() > until {
            let _ = child.kill();
            hung = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait();
    let ws = cleanup.ws.take().unwrap();
    let unmount = [("workspace", t(&ws)), ("discard", SdkValue::Bool(true))];
    ok(&home, "workspace.unmount", &unmount);

    assert!(!hung, "layerfs did not end within {DEADLINE:?}");
    let status = status.unwrap();
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert_eq!(String::from_utf8_lossy(&out), "early\nlate\n", "stdout");
    assert_eq!(String::from_utf8_lossy(&err), "eearly\nelate\n", "stderr");
    first_shut.sort();
    assert_eq!(
        first_shut,
        [("stderr", true), ("stdout", true)],
        "each stream's first output must reach this process while the command runs \
         (true: the command still waited on its gate); false means it came only after \
         the command was let go at the {FALLBACK:?} fallback"
    );
    assert!(
        released,
        "the gate was removed at the fallback, not on live output"
    );
}
