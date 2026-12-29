//! A copy of the test binary whose parent denies it every further thread
//! (layerfs-project#213). Linux only: the parent lowers the copy's soft
//! `RLIMIT_NPROC` with `prlimit --pid=<pid> --nproc=<soft>:<hard>`, so a
//! thread start meets the kernel's own refusal. Elsewhere, or without
//! `prlimit`, [`Parent::start`] answers `None` and the case says it was not
//! run.
//!
//! A step that must meet the refusal at its second thread or a later one
//! uses [`Parent::admit_only`]: the copy then refuses its own thread starts
//! past a count (`thread_admission.rs`). `RLIMIT_NPROC` cannot say this, as
//! it counts the user's every task and other programs start and end some at
//! any time; [`Parent::deny`]'s limit of 1 is below any such count.
//!
//! One test function holds both sides. In the copy [`copy`] is `Some`: it
//! makes its fixture from [`ARG`], says it is ready ([`Copy::ready`]), runs
//! the step under the limit and reports its line ([`Copy::limited`]), waits
//! for the limit to go, runs the recovered step and reports that
//! ([`Copy::restored`]). The parent makes the fixture, starts the copy at
//! the same test, and reads the two lines. A copy that denies itself its
//! threads another way, before [`Copy::ready`], is only waited for.
#![allow(dead_code)]
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

#[path = "thread_admission.rs"]
mod admission;

/// The variable that makes a process the copy of role `role`.
const ROLE: &str = "LAYERFS_TEST_THREAD_LIMIT";
/// How long each side waits for the other's next line.
const WAIT: Duration = Duration::from_secs(60);
const READY: &str = "THREAD_LIMIT ready";
const LIMITED: &str = "THREAD_LIMIT limited ";
const RESTORED: &str = "THREAD_LIMIT restored ";

/// The copy's fixture path, as the parent set it.
pub const ARG: &str = "LAYERFS_TEST_THREAD_LIMIT_ARG";

/// In a copy of `role`, its side of the protocol; `None` in the parent and
/// in a copy of another role.
pub fn copy(role: &str) -> Option<Copy> {
    std::env::var(ROLE)
        .is_ok_and(|found| found == role)
        .then_some(Copy)
}

/// The copy's side of the protocol.
pub struct Copy;

impl Copy {
    /// The fixture path the parent set.
    pub fn arg(&self) -> PathBuf {
        PathBuf::from(std::env::var_os(ARG).expect("the parent's fixture path"))
    }

    /// Says the fixture is ready; returns once the parent set the limit, or
    /// named the threads this copy still admits.
    pub fn ready(&self) {
        said(READY);
        if let Ok(more) = heard().trim().parse() {
            admission::admit(more);
        }
    }

    /// Reports the limited step's `line`; returns once the parent lifted
    /// the limit.
    pub fn limited(&self, line: impl std::fmt::Display) {
        said(format!("{LIMITED}{line}"));
        heard();
        admission::lift();
    }

    /// Reports the recovered step's `line`.
    pub fn restored(&self, line: impl std::fmt::Display) {
        said(format!("{RESTORED}{line}"));
    }
}

fn said(line: impl std::fmt::Display) {
    println!("{line}");
    let _ = std::io::stdout().flush();
}

/// Waits for the parent's next line; its end is the parent's end.
fn heard() -> String {
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    if !read.is_ok_and(|read| read > 0) {
        eprintln!("THREAD_LIMIT the parent is gone");
        std::process::exit(1);
    }
    line
}

/// The threads of this process that have not begun to end (Linux's `/proc`;
/// 0 elsewhere). A joined thread is one that has: the kernel wakes its
/// joiner before it takes the thread off this list.
pub fn running() -> usize {
    const PF_EXITING: u32 = 0x4;
    std::fs::read_dir("/proc/self/task").map_or(0, |tasks| {
        tasks
            .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("stat")).ok())
            .filter(|stat| {
                // after the name: state, ppid, pgrp, session, tty, tpgid, flags
                let flags = (stat.rsplit_once(") "))
                    .and_then(|(_, fields)| fields.split(' ').nth(6)?.parse::<u32>().ok())
                    .expect("a task's flags");
                flags & PF_EXITING == 0
            })
            .count()
    })
}

/// The parent's side: a running copy whose lines arrive as they are written.
pub struct Parent {
    child: Option<Child>,
    stdin: ChildStdin,
    lines: Receiver<String>,
    /// The soft limit the copy started with.
    soft: String,
    hard: String,
    /// The threads the copy still admits, when it counts them itself.
    admitted: Option<usize>,
}

impl Parent {
    /// Starts a copy of this binary at test `entry` (its full name) in
    /// `role`, with `arg` as its [`ARG`]; `None` when this host or process
    /// cannot enforce `RLIMIT_NPROC` through `prlimit` (non-Linux, nested
    /// copy, UID 0, or `CAP_SYS_ADMIN` / `CAP_SYS_RESOURCE` in `CapEff`).
    pub fn start(role: &str, entry: &str, arg: &Path) -> Option<Self> {
        if !rlimit_enforced() {
            return None;
        }
        Self::start_child(role, entry, arg)
    }

    /// Starts a copy without checking `prlimit`, for tests that deny threads
    /// through the `pids` cgroup controller (which still binds root).
    pub fn start_in_cgroup(role: &str, entry: &str, arg: &Path) -> Option<Self> {
        if !cfg!(target_os = "linux") || std::env::var_os(ROLE).is_some() {
            return None;
        }
        Self::start_child(role, entry, arg)
    }

    fn start_child(role: &str, entry: &str, arg: &Path) -> Option<Self> {
        if !cfg!(target_os = "linux") || std::env::var_os(ROLE).is_some() {
            return None;
        }
        // names this process's limits and changes none
        let named = Command::new("prlimit")
            .args(["--pid", &std::process::id().to_string()])
            .output();
        if !named.is_ok_and(|named| named.status.success()) {
            return None;
        }
        let mut child = Command::new(std::env::current_exe().expect("this test binary"))
            .args(["--exact", entry, "--nocapture", "--test-threads", "1"])
            .env(ROLE, role)
            .env(ARG, arg)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the copy starts");
        let stdout = child.stdout.take().expect("the copy's stdout");
        let stdin = child.stdin.take().expect("the copy's stdin");
        let (sent, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let _ = sent.send(line);
            }
        });
        Some(Self {
            child: Some(child),
            stdin,
            lines,
            soft: String::new(),
            hard: String::new(),
            admitted: None,
        })
    }

    /// Waits for the copy's `ready`.
    pub fn ready(&mut self) {
        self.until(READY);
    }

    /// Waits for the copy's `ready`, then lets it start no further task.
    pub fn deny(&mut self) {
        self.limits();
        self.set("1");
    }

    /// Waits for the copy's `ready`, then lets its step start `more` threads
    /// and no further one, whether or not those have ended by then. Threads
    /// of other programs do not count, nor does a process the step starts;
    /// only the kernel listener also counts threads after exec. These tests
    /// use single-threaded stand-ins for external commands.
    pub fn admit_only(&mut self, more: usize) {
        self.ready();
        self.admitted = Some(more);
    }

    /// Waits for the copy's `ready` and names its limits.
    fn limits(&mut self) {
        self.ready();
        let text = std::fs::read_to_string(format!(
            "/proc/{}/limits",
            self.child.as_ref().expect("a running copy").id()
        ))
        .expect("the copy's limits");
        let line = text
            .lines()
            .find(|line| line.starts_with("Max processes"))
            .expect("a Max processes line");
        let mut words = line.split_whitespace().skip(2);
        self.soft = words.next().expect("a soft limit").to_owned();
        self.hard = words.next().expect("a hard limit").to_owned();
    }

    /// Lets the copy go on under the limit; its limited step's line.
    pub fn limited(&mut self) -> String {
        match self.admitted.take() {
            Some(more) => self.tell(&more.to_string()),
            None => self.go(),
        }
        self.until(LIMITED)
    }

    /// Lifts the limit, unless the copy denied itself its threads; its
    /// recovered step's line.
    pub fn restored(&mut self) -> String {
        if !self.soft.is_empty() {
            self.set(&self.soft);
        }
        self.go();
        self.until(RESTORED)
    }

    /// Waits for the copy to end, as it must: with its one test passed.
    pub fn finish(&mut self) {
        let deadline = Instant::now() + WAIT;
        let child = self.child.as_mut().expect("a running copy");
        loop {
            match child.try_wait().expect("the copy is waited for") {
                Some(status) => {
                    assert!(status.success(), "the copy failed: {status}");
                    return;
                }
                None if Instant::now() >= deadline => {
                    panic!("the copy did not end within {WAIT:?}")
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// Sets the copy's soft `RLIMIT_NPROC` to `soft`, its hard one kept.
    fn set(&self, soft: &str) {
        let pid = self.child.as_ref().expect("a running copy").id();
        let set = Command::new("prlimit")
            .arg(format!("--pid={pid}"))
            .arg(format!("--nproc={soft}:{}", self.hard))
            .output()
            .expect("prlimit runs");
        assert!(
            set.status.success(),
            "prlimit --pid={pid} --nproc={soft}:{}: {}",
            self.hard,
            String::from_utf8_lossy(&set.stderr)
        );
    }

    fn go(&mut self) {
        self.tell("go");
    }

    fn tell(&mut self, line: &str) {
        let _ = self.stdin.write_all(format!("{line}\n").as_bytes());
        let _ = self.stdin.flush();
    }

    /// What the copy wrote after `marker`, on the first line holding it.
    fn until(&self, marker: &str) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            match self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) => {
                    if let Some((_, found)) = line.split_once(marker) {
                        return found.trim().to_owned();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("the copy said no `{marker}` within {WAIT:?}")
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("the copy ended before it said `{marker}`")
                }
            }
        }
    }
}

fn rlimit_enforced() -> bool {
    if !cfg!(target_os = "linux") || std::env::var_os(ROLE).is_some() {
        return false;
    }
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    let uid = status
        .lines()
        .find(|line| line.starts_with("Uid:"))
        .is_some_and(|line| {
            let mut fields = line.split_whitespace().skip(1);
            matches!(
                (fields.next(), fields.next()),
                (Some(real), Some(effective)) if real != "0" && effective != "0"
            )
        });
    if !uid {
        return false;
    }
    // `CAP_SYS_ADMIN` (21) and `CAP_SYS_RESOURCE` (24) bypass `RLIMIT_NPROC`.
    const EXEMPT_CAPS: u64 = (1u64 << 21) | (1u64 << 24);
    status
        .lines()
        .find(|line| line.starts_with("CapEff:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .is_some_and(|caps| (caps & EXEMPT_CAPS) == 0)
}

impl Drop for Parent {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
