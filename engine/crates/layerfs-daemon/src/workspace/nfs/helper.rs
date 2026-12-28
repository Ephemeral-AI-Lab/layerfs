//! One bounded NFS client helper attempt, including post-KILL observation.
use layerfs_nfs::Server;
use layerfs_os::process::Retained;
#[cfg(unix)]
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
#[cfg(unix)]
use std::{process::Stdio, time::Instant};

/// How long one helper run may take before it is killed and reported.
pub const HELPER_WAIT: Duration = Duration::from_secs(60);
pub const REAP_WAIT: Duration = Duration::from_secs(5);
const PAUSE: Duration = Duration::from_millis(5);
const OUTPUT: usize = 2048;
/// What a helper's reported output shows in place of its export's path.
const HIDDEN: &str = "<hidden>";

/// A fresh path for one export: `/` and 128 bits of the operating system's
/// randomness in hexadecimal. This path is what admits a client. The daemon
/// gives it to the helpers and writes it to no log, record, receipt or error.
pub(super) fn export_path() -> io::Result<String> {
    #[cfg(windows)]
    let bytes = layerfs_protocol::duplex::fresh_nonce()?;
    #[cfg(not(windows))]
    let bytes = {
        let mut bytes = [0; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        bytes
    };
    Ok(format!("/{:032x}", u128::from_ne_bytes(bytes)))
}

/// One helper command; `{port}`, `{export}` (the export's path, with its
/// leading `/`) and `{dir}` in its words are replaced. A mount helper must
/// mount `127.0.0.1:{export}`: the export refuses every other path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Helper(pub Vec<String>);
impl Helper {
    /// Splits a configured command line on whitespace.
    pub fn words(line: &str) -> Option<Self> {
        let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        (!words.is_empty()).then_some(Self(words))
    }
    /// Whether this helper can detach lazily: `-l`/`--lazy` (also inside a
    /// combined word such as `-fl`) asks the kernel to drop the mount from the
    /// host's table before its superblock goes. The table then cannot witness
    /// that the client's mount ended, so a vanished entry proves nothing.
    pub fn lazy(&self) -> bool {
        self.0.iter().any(|word| {
            word == "--lazy"
                || (word.starts_with('-') && !word.starts_with("--") && word.contains('l'))
        })
    }
    fn command(&self, address: &Address, directory: &str) -> Option<Command> {
        let port = address.port.to_string();
        let mut words = self.0.iter().map(|word| {
            word.replace("{port}", &port)
                .replace("{export}", &address.path)
                .replace("{dir}", directory)
        });
        let mut command = Command::new(words.next()?);
        command.args(words);
        Some(command)
    }
}

/// Where a helper finds an export. It keeps no hold on the [`Server`], which a
/// teardown needs to itself, also while a flush runs. No `Debug`: it would
/// print the path.
pub(super) struct Address {
    port: u16,
    path: String,
}
impl Address {
    pub fn of(server: &Server) -> Self {
        Self {
            port: server.local_addr().port(),
            path: server.path().to_owned(),
        }
    }
}

pub(super) enum Ran {
    Done,
    /// The helper exited with its own failure status and said `busy`.
    Busy(String),
    /// The helper exited with its own failure status, or never started.
    Failed(String),
    /// The helper ended on a signal it did not exit with: another process's
    /// kill (an OOM kill, an external `kill`) or a crash. Its effects are
    /// failed as for `Failed`, but a child it started (Linux `umount.nfs`)
    /// may outlive it.
    Signaled(String),
    /// Timeout or observation failure after spawn: effects are not known.
    /// The flag says whether the killed helper's exit was then observed: a
    /// helper still running may still be inside the kernel's unmount.
    Interrupted(String, bool),
}
impl Ran {
    /// Whether the helper is known to have ended, so no unmount of its own
    /// is still in progress. On Linux a plain `umount` takes the mount out of
    /// the table before the superblock shuts down (that shutdown flushes
    /// through the export), so only an ended helper lets the table witness
    /// the mount's end.
    pub fn ended(&self) -> bool {
        !matches!(self, Ran::Interrupted(_, false))
    }
    /// Whether the helper answered with its own exit status (busy or failed),
    /// or never started, so nothing it began can still be in the kernel's
    /// unmount and asking for it again cannot overlap it (#1230). A helper
    /// that ended on a signal never counts, nor one killed at its deadline,
    /// reaped or not ([`ended`](Self::ended) may still be true for both).
    pub fn answered(&self) -> bool {
        matches!(self, Ran::Busy(_) | Ran::Failed(_))
    }
}

/// Retained children are never waited on synchronously or signalled twice.
/// The retained queue's one background thread reaps their exits and records
/// their status; its bound is that thread, not time.
#[derive(Debug)]
pub(super) struct Helpers {
    retained: Retained,
    helper_wait: Duration,
    reap_wait: Duration,
}
impl Helpers {
    pub fn new(helper_wait: Duration, reap_wait: Duration) -> Arc<Self> {
        Arc::new(Self {
            retained: Retained::default(),
            helper_wait,
            reap_wait,
        })
    }
    pub fn reap(&self) -> bool {
        self.retained.reap()
    }
    pub fn reaped(&self) -> Vec<(u32, String)> {
        self.retained.exits()
    }
    #[cfg(not(unix))]
    pub fn run(self: &Arc<Self>, _helper: &Helper, _address: &Address, _directory: &str) -> Ran {
        Ran::Failed("Unix mount helpers are unavailable".into())
    }

    #[cfg(unix)]
    pub fn run(self: &Arc<Self>, helper: &Helper, address: &Address, directory: &str) -> Ran {
        self.reap();
        let Some(mut command) = helper.command(address, directory) else {
            return Ran::Failed("empty helper command".into());
        };
        let mut child = match command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => return Ran::Failed(format!("{:?}: {error}", helper.0.first())),
        };
        let mut pipes: Vec<Box<dyn Read>> = Vec::new();
        let mut pipe_error = None;
        // Even an exited helper can leave a descendant holding its pipe open.
        // Never wait for EOF, and drain while it runs so verbose helpers progress.
        for pipe in [
            child.stderr.take().map(|pipe| {
                let result = fcntl(&pipe, FcntlArg::F_SETFL(OFlag::O_NONBLOCK));
                (Box::new(pipe) as Box<dyn Read>, result)
            }),
            child.stdout.take().map(|pipe| {
                let result = fcntl(&pipe, FcntlArg::F_SETFL(OFlag::O_NONBLOCK));
                (Box::new(pipe) as Box<dyn Read>, result)
            }),
        ]
        .into_iter()
        .flatten()
        {
            match pipe.1 {
                Ok(_) => pipes.push(pipe.0),
                Err(error) => pipe_error = Some(format!("helper output: {error}")),
            }
        }
        let mut output = Vec::new();
        let deadline = Instant::now() + self.helper_wait;
        let status = loop {
            drain(&mut pipes, &mut output);
            if let Some(error) = pipe_error.take() {
                break Err(error);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(PAUSE),
                Ok(None) => break Err(format!("helper did not finish in {:?}", self.helper_wait)),
                Err(error) => break Err(format!("helper wait: {error}")),
            }
        };
        let status = match status {
            Ok(status) => Ok(status),
            Err(detail) => {
                let kill = child.kill();
                let deadline = Instant::now() + self.reap_wait;
                let reaped = if self.reap_wait.is_zero() {
                    None
                } else {
                    loop {
                        match child.try_wait() {
                            Ok(Some(status)) => break Some(status),
                            Ok(None) if Instant::now() < deadline => std::thread::sleep(PAUSE),
                            Ok(None) | Err(_) => break None,
                        }
                    }
                };
                let pid = child.id();
                let disposition = match reaped {
                    Some(status) => {
                        self.retained.record(pid, status);
                        format!("exit reaped ({status})")
                    }
                    None => {
                        self.retained.retain(child);
                        format!("exit not observed after {:?}; helper may remain in kernel wait; child custody retained", self.reap_wait)
                    }
                };
                Err((
                    format!("{detail}; pid={pid}; KILL={kill:?}; {disposition}"),
                    reaped.is_some(),
                ))
            }
        };
        drain(&mut pipes, &mut output);
        let output = without_path(&String::from_utf8_lossy(&output), &address.path);
        match status {
            Ok(status) if status.success() => Ran::Done,
            Ok(status) => {
                let detail = format!(
                    "{status}: {}{}",
                    without_advice(output.trim()),
                    refused_cause(&output)
                );
                if status.code().is_none() {
                    Ran::Signaled(detail)
                } else if output.to_ascii_lowercase().contains("busy") {
                    Ran::Busy(detail)
                } else {
                    Ran::Failed(detail)
                }
            }
            Err((detail, ended)) => Ran::Interrupted(format!("{detail}: {}", output.trim()), ended),
        }
    }
}

/// Whether the host's table still lists `directory`: the path as configured,
/// or the same name below the canonical mount home (`/var` and `/tmp` are
/// `/private/var` and `/private/tmp` on macOS, which is what the table
/// prints). Only the home is resolved. Resolving the mount directory itself
/// would look the path up through the mount: against a wedged NFS client that
/// lookup can block with no bound, and it fails (EIO, ETIMEDOUT) exactly while
/// the mount is in trouble, which would read as "not mounted".
pub(super) fn listed(points: &[PathBuf], home: &Path, directory: &Path) -> bool {
    if points.iter().any(|point| point == directory) {
        return true;
    }
    let (Some(name), Ok(real)) = (directory.file_name(), home.canonicalize()) else {
        return false;
    };
    points.iter().any(|point| point == &real.join(name))
}

/// Mount points at or under `home`, deepest first, from `table` or the host's
/// mount table (`mount` on macOS, `/proc/self/mountinfo` on Linux).
#[cfg(not(unix))]
pub(super) fn mounted_under(_home: &Path, _table: Option<&Path>) -> io::Result<Vec<PathBuf>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Unix mount table",
    ))
}

#[cfg(unix)]
pub(super) fn mounted_under(home: &Path, table: Option<&Path>) -> io::Result<Vec<PathBuf>> {
    let points: Vec<PathBuf> = if let Some(table) = table {
        let text = match std::fs::read_to_string(table) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        (text.lines().map(str::trim).filter(|l| !l.is_empty()))
            .map(PathBuf::from)
            .collect()
    } else {
        // One bounded listing: a `mount` that waits is killed and read as an
        // unreadable table, never as "not mounted".
        #[cfg(target_os = "macos")]
        let points = (layerfs_os::process::mount_table()?.lines())
            .filter_map(|l| Some(PathBuf::from(l.split_once(" on ")?.1.rsplit_once(" (")?.0)))
            .collect();
        #[cfg(not(target_os = "macos"))]
        let points = (std::fs::read_to_string("/proc/self/mountinfo")?.lines())
            .filter_map(|line| line.split(' ').nth(4))
            .map(|point| PathBuf::from(point.replace("\\040", " ").replace("\\011", "\t")))
            .collect();
        points
    };
    let real = home.canonicalize().ok();
    let mut found: Vec<PathBuf> = (points.into_iter())
        .filter(|p| p.starts_with(home) || real.as_deref().is_some_and(|r| p.starts_with(r)))
        .collect();
    found.sort_by_key(|point| std::cmp::Reverse(point.components().count()));
    found.dedup();
    Ok(found)
}

/// A helper's output with [`HIDDEN`] in place of its export's path, which a
/// mount helper prints when it fails. Output that filled [`OUTPUT`] may end
/// inside the path: that beginning of it goes too.
fn without_path(output: &str, path: &str) -> String {
    let secret = path.trim_start_matches('/');
    let mut said = output.replace(secret, HIDDEN);
    if output.len() >= OUTPUT {
        let cut = (1..secret.len())
            .rev()
            .find(|&cut| said.ends_with(&secret[..cut]));
        said.truncate(said.len() - cut.unwrap_or(0));
    }
    said
}

/// The advice macOS `umount` ends a busy answer with. `diskutil` would
/// unmount around the daemon, which would still hold the Workspace.
const DISKUTIL_ADVICE: &str = " -- try 'diskutil unmount'";

/// A helper's answer without [`DISKUTIL_ADVICE`] at the end of a line; every
/// other word it printed, on that line and the others, is kept.
fn without_advice(output: &str) -> String {
    (output.lines())
        .map(|line| line.strip_suffix(DISKUTIL_ADVICE).unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The end of what macOS `umount` prints when the kernel refuses the
/// `unmount(2)` call itself: `unmount(<path>): Operation not permitted`.
const REFUSED: &str = "): Operation not permitted";

/// Where such a refusal's cause is (#1243): a macOS policy that refuses an
/// unmount writes its name to the kernel log, and its System Policy judges
/// the helper as the app whose process started this daemon, not as the
/// caller, so the caller's own `umount` may pass.
const REFUSED_CAUSE: &str = "; a macOS policy that refused it is named in the kernel log (`log show --last 1h --predicate 'sender == \"Sandbox\" AND eventMessage CONTAINS \"file-unmount\"'`), and a `System Policy` refusal judges this helper as the app that started the daemon";

/// [`REFUSED_CAUSE`] when a line of the helper's answer is macOS `umount`'s
/// kernel refusal; empty for every other answer.
fn refused_cause(output: &str) -> &'static str {
    let refused = (output.lines())
        .any(|line| line.contains("unmount(") && line.trim_end().ends_with(REFUSED));
    if refused {
        REFUSED_CAUSE
    } else {
        ""
    }
}

fn drain(pipes: &mut [Box<dyn Read>], output: &mut Vec<u8>) {
    for pipe in pipes {
        let mut bytes = [0; OUTPUT];
        // One bounded read per pipe and observation: even continuous output
        // cannot defer the helper's deadline. Excess bytes are discarded.
        match pipe.read(&mut bytes) {
            Ok(count) => output.extend_from_slice(&bytes[..count.min(OUTPUT - output.len())]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {}
        }
    }
}
