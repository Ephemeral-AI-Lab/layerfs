//! The test side of a stage boundary (`layerfs-store` `admin/stage.rs`):
//! a call started parked at one named point, then killed there or stopped,
//! or released to park again at a later point it was started with.
use crate::common::{text, LAYERFS};
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long each wait of a case may take before it is a hang.
pub const WAIT: Duration = Duration::from_secs(60);
const GATE_ENV: &str = "LAYERFS_STAGE_GATE";
const POINT_ENV: &str = "LAYERFS_STAGE_POINT";

/// How a case stops the parked call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kill {
    /// `SIGKILL`: the process ends at the boundary.
    Sigkill,
    /// `SIGINT`: the call's own stop request, met at its next stop check.
    Sigint,
}

/// A short socket path (`SUN_LEN`), one per gate.
fn socket() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    PathBuf::from(format!(
        "/tmp/lfs-stage-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// A `layerfs` call parked at its boundary.
pub struct Parked {
    child: Child,
    listener: UnixListener,
    stream: UnixStream,
    /// The call's other threads, each standing at a point of its own.
    others: Vec<UnixStream>,
    socket: PathBuf,
    stdout: Option<JoinHandle<Vec<u8>>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
    point: String,
}

/// What a stopped call answered.
#[derive(Debug)]
pub struct Ended {
    pub status: ExitStatus,
    #[allow(dead_code)]
    pub stdout: String,
    pub stderr: String,
}

impl Ended {
    /// The JSON refusal the call wrote last on stderr.
    pub fn refusal(&self) -> Option<SdkValue> {
        self.stderr
            .lines()
            .map(str::trim)
            .rfind(|line| line.starts_with('{') && line.contains("\"error\""))
            .and_then(|line| json::parse(line).ok())
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> Option<JoinHandle<Vec<u8>>> {
    let mut pipe = pipe?;
    Some(std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    }))
}

fn joined(handle: Option<JoinHandle<Vec<u8>>>) -> String {
    handle
        .map(|h| text(&h.join().unwrap_or_default()))
        .unwrap_or_default()
}

/// Waits for `child` to end, at most [`WAIT`]: reaching it fails the case.
fn wait_until(child: &mut Child, what: &str) -> ExitStatus {
    let until = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("the child's status") {
            return status;
        }
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what}: the call did not end within {WAIT:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Starts `layerfs <words> --json --detail` on `home` parked at
/// `<call>:<point>`, and waits until it stands there.
pub fn park(home: &Path, words: &[&str], call: &str, point: &str) -> Parked {
    park_at(home, words, call, &[point])
}

/// [`park`] at the first of `points`; the call parks at each later one in
/// turn once released there ([`Parked::signal_then_park`]).
pub fn park_at(home: &Path, words: &[&str], call: &str, points: &[&str]) -> Parked {
    let named: Vec<String> = points.iter().map(|p| format!("{call}:{p}")).collect();
    park_named(home, words, &named)
}

/// [`park_at`] with each point named in full (`<call>:<Point>`), so a case
/// may name points of several calls (`layerfs:WaitFails` beside a call's).
pub fn park_named(home: &Path, words: &[&str], named: &[String]) -> Parked {
    let socket = socket();
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("the stage gate socket");
    listener.set_nonblocking(true).expect("a nonblocking gate");
    let mut child = Command::new(LAYERFS)
        .args(words)
        .args(["--json", "--detail"])
        .env("LAYERFS_ROOT", crate::root::root_of(home))
        .env(GATE_ENV, &socket)
        .env(POINT_ENV, named.join(","))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the parked layerfs call");
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let mut others = Vec::new();
    let stream = match reached(&listener, &mut child, &named[0], &mut others) {
        Ok(stream) => stream,
        Err(status) => {
            let (out, err) = (joined(stdout), joined(stderr));
            panic!("{words:?} ended before {}: {status}: {out} {err}", named[0]);
        }
    };
    Parked {
        child,
        listener,
        stream,
        others,
        socket,
        stdout,
        stderr,
        point: named[0].clone(),
    }
}

/// Waits, at most [`WAIT`], until `child` stands at `named` on `listener`;
/// its end first answers its status. A thread that reaches the point of
/// another call before that is left standing there, in `others`.
fn reached(
    listener: &UnixListener,
    child: &mut Child,
    named: &str,
    others: &mut Vec<UnixStream>,
) -> Result<UnixStream, ExitStatus> {
    let until = Instant::now() + WAIT;
    let call = |point: &str| point.split(':').next().map(str::to_owned);
    loop {
        let (stream, point) = arrived(listener, child, named, until)?;
        if point == named {
            return Ok(stream);
        }
        assert_ne!(call(&point), call(named), "{point}: parked before {named}");
        others.push(stream);
    }
}

/// The next thread of `child` that stands at a point, and that point.
fn arrived(
    listener: &UnixListener,
    child: &mut Child,
    named: &str,
    until: Instant,
) -> Result<(UnixStream, String), ExitStatus> {
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.try_wait().expect("the child's status") {
                    return Err(status);
                }
                assert!(Instant::now() < until, "the call never reached {named}");
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("stage gate accept: {error}"),
        }
    };
    stream.set_nonblocking(false).expect("a blocking gate");
    stream
        .set_read_timeout(Some(WAIT))
        .expect("a bounded gate read");
    let mut line = String::new();
    BufReader::new(&stream)
        .read_line(&mut line)
        .expect("the parked call's line");
    Ok((stream, line.trim_end().to_owned()))
}

impl Parked {
    /// Stops the parked call by `how`: `None` after a `SIGKILL` (asserted),
    /// else what the stopped call answered.
    pub fn stop(self, how: Kill) -> Option<Ended> {
        match how {
            Kill::Sigkill => {
                self.sigkill();
                None
            }
            Kill::Sigint => Some(self.signal(Signal::SIGINT)),
        }
    }

    /// `SIGKILL`s the call where it stands.
    pub fn sigkill(mut self) {
        self.child.kill().expect("SIGKILL the parked call");
        let status = wait_until(&mut self.child, &self.point);
        assert_eq!(status.signal(), Some(9), "{}: {status:?}", self.point);
    }

    /// Sends `signal` and releases the call once it has seen its stop.
    fn release(&mut self, signal: Signal) {
        kill(Pid::from_raw(self.child.id() as i32), signal).expect("signal the parked call");
        self.stream
            .write_all(b"S")
            .expect("release the parked call");
        let mut seen = [0u8; 1];
        let mut stream = &self.stream;
        stream.read_exact(&mut seen).expect("the call's stop ack");
        assert_eq!(seen[0], b's', "{}: the call never saw its stop", self.point);
    }

    /// Sends `signal`, releases the call once it has seen its stop, and
    /// waits until it stands at `point`, a later point of [`park_at`].
    /// Unused until `store.upgrade` has a SQLite step to stop in again.
    #[allow(dead_code)]
    pub fn signal_then_park(&mut self, signal: Signal, point: &str) {
        self.release(signal);
        let call = self.point.split(':').next().unwrap_or_default();
        let named = format!("{call}:{point}");
        match reached(&self.listener, &mut self.child, &named, &mut self.others) {
            Ok(stream) => self.stream = stream,
            Err(status) => panic!("{}: ended before {named}: {status}", self.point),
        }
        self.point = named;
    }

    /// Sends `signal`, releases the call once it has seen its stop, and
    /// waits for its answer.
    pub fn signal(mut self, signal: Signal) -> Ended {
        self.release(signal);
        self.ended()
    }

    /// Sends `signal` to the parked call and leaves it parked.
    #[allow(dead_code)]
    pub fn send(&self, signal: Signal) {
        kill(Pid::from_raw(self.child.id() as i32), signal).expect("signal the parked call");
    }

    /// Whether the parked call's process has ended.
    #[allow(dead_code)]
    pub fn gone(&mut self) -> bool {
        self.child.try_wait().expect("the child's status").is_some()
    }

    /// Releases the parked call with no stop: it goes on from its point.
    #[allow(dead_code)]
    pub fn go(&mut self) {
        self.stream
            .write_all(b"G")
            .expect("release the parked call");
    }

    /// Waits for the call's answer.
    pub fn ended(mut self) -> Ended {
        let status = wait_until(&mut self.child, &self.point);
        Ended {
            status,
            stdout: joined(self.stdout.take()),
            stderr: joined(self.stderr.take()),
        }
    }
}
