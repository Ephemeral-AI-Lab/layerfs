//! A host command waits in a `bash` until its caller's record says how to
//! stop it, and only then does that process become the command.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_os::process::LocalProcess;
use layerfs_sandbox::cancel::{ExecSlot, Stop};
use layerfs_sandbox::process::Sandbox;
use layerfs_sandbox::{CommandIdentity, ContainerId, ExecRequest};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// An exported function that would answer the wait at once, if the holding
/// shell took it from the environment.
const READ: &str = "BASH_FUNC_read%%=() {  :\n}";

/// A process Sandbox standing on this test's own process, in a folder any
/// user may write, which goes with it.
struct Fixture {
    base: PathBuf,
    sandbox: Sandbox,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().canonicalize().unwrap();
        let base = base.join(format!("lfs-held-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("box")).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
        let id = ContainerId::parse(&"a".repeat(64)).unwrap();
        let live = LocalProcess::observe(std::process::id()).unwrap();
        let sandbox = Sandbox::reopen(base.join("box"), id, live, 1, Vec::new()).unwrap();
        Self { base, sandbox }
    }

    fn request(&self, script: &str, stdin: Option<&[u8]>, environment: &[&str]) -> ExecRequest {
        let (uid, gid) = (nix::unistd::getuid(), nix::unistd::getgid());
        ExecRequest {
            identity: match uid.is_root() {
                true => CommandIdentity {
                    uid: 65534,
                    gid: 65534,
                },
                false => CommandIdentity {
                    uid: uid.as_raw(),
                    gid: gid.as_raw(),
                },
            },
            arguments: ["bash", "-c", script].map(String::from).to_vec(),
            environment: environment.iter().map(|&entry| entry.into()).collect(),
            directory: self.base.display().to_string(),
            stdin: stdin.map(<[u8]>::to_vec),
        }
    }

    /// What makes `bash -c` run a `.bashrc`, which is `script`.
    fn ssh(&self, script: &str) -> [String; 2] {
        std::fs::write(self.base.join(".bashrc"), script).unwrap();
        let home = format!("HOME={}", self.base.display());
        [home, "SSH_CLIENT=::1 1 2".into()]
    }

    /// How `request` ended, held until `told` has its stop handle, or with no
    /// `told` started directly.
    fn ran(&self, request: &ExecRequest, told: Option<Told>) -> String {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let slot = told.map(|spawned| ExecSlot {
            workspace: "ws1",
            exec: "e1",
            spawned,
        });
        let ended = match self.sandbox.run_in(request, slot, &mut out, &mut err) {
            Ok(exit) => format!(
                "exit {} of {} + {} bytes",
                exit.code, exit.stdout_bytes, exit.stderr_bytes
            ),
            Err(failure) => format!("attempted {} {:?}", failure.attempted, failure.cause),
        };
        format!(
            "{ended}\n{}\n{}",
            out.escape_ascii(),
            String::from_utf8_lossy(&err)
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// What the caller does with the stop handle.
type Told<'a> = &'a mut dyn FnMut(&Stop) -> io::Result<()>;

/// The caller goes away while it writes the record: its ends of the pipes
/// close, as when it is killed.
#[test]
fn a_command_whose_caller_is_gone_before_the_record_never_runs() {
    let fixture = Fixture::new("gone");
    let ssh = fixture.ssh("echo > ran");
    let ssh = [ssh[0].as_str(), ssh[1].as_str()];
    for environment in [&[][..], &[READ], &["SHELLOPTS=xtrace"], &["TMOUT=1"], &ssh] {
        let request = fixture.request("echo > ran; exec sleep 600", None, environment);
        let mut leader = None;
        let gone = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.ran(
                &request,
                Some(&mut |stop| {
                    if let Stop::Group { leader: one, .. } = stop {
                        leader = Some(*one);
                    }
                    panic!("the caller is gone")
                }),
            )
        }));
        assert!(gone.is_err());
        let leader: LocalProcess = leader.unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while leader.alive() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let left = leader.alive();
        if left {
            let group = nix::unistd::Pid::from_raw(leader.pid as i32);
            nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL).unwrap();
        }
        assert!(!left, "it runs with no caller and no record");
        assert!(!fixture.base.join("ran").exists(), "it ran");
    }
}

/// Neither does one whose record is gone (its Workspace was unmounted while
/// its caller was stopped) or was cancelled as it started, whatever its
/// input holds.
#[test]
fn a_command_whose_record_refuses_it_never_runs() {
    let fixture = Fixture::new("refused");
    for (kind, says) in [
        (io::ErrorKind::Other, "the command's record was removed"),
        (io::ErrorKind::Interrupted, "exit 137"),
    ] {
        for input in [None, Some(&b"\n\n"[..])] {
            let request = fixture.request("echo > ran", input, &[]);
            let refused = fixture.ran(
                &request,
                Some(&mut |_| {
                    // time in which one that is not held would run
                    std::thread::sleep(Duration::from_millis(200));
                    Err(io::Error::new(kind, "the command's record was removed"))
                }),
            );
            assert!(refused.contains(says), "{refused}");
            assert!(!fixture.base.join("ran").exists(), "it ran");
        }
    }
}

/// A script, its input and its environment.
type Case<'a> = (&'a str, Option<&'a [u8]>, &'a [&'a str]);

/// What a command sees and how it ends is what a direct start gives.
#[test]
fn a_held_command_is_the_command_a_direct_start_runs() {
    let fixture = Fixture::new("same");
    let big: Vec<u8> = (0..300_000u32).map(|n| n as u8).collect();
    // what stdin is, from its descriptor: macOS's `stat`, else GNU's
    let stdin = "wc -c; stat -f %HT 2>/dev/null || stat -c %F -";
    let sees = "env | sort; declare -F; set -o; shopt; pwd; id; umask; ls /dev/fd | wc -l; \
                echo $0 $#; ps -o pgid= -p $$ | grep -qw $$ && echo leads";
    let ssh = fixture.ssh("echo rc; cat");
    let ssh = [ssh[0].as_str(), ssh[1].as_str()];
    let cases: &[Case] = &[
        ("echo command", None, &ssh),
        ("echo command; cat", Some(b"in\n"), &ssh),
        ("exit 7", None, &[]),
        ("kill -TERM $$", None, &[]),
        ("kill -INT $$", None, &[]),
        // a signal the callers ignore has its default action in a command
        ("kill -PIPE $$", None, &[]),
        ("echo out; echo err >&2", None, &[]),
        (sees, None, &["A=b c", "EMPTY=", "LINES2=a\nb", "my.var=1"]),
        (sees, None, &["SHLVL=5", "OLDPWD=/usr", "PWD=/usr", "_=x"]),
        (sees, None, &["POSIXLY_CORRECT=1", "IFS=x", "TMOUT=1"]),
        (sees, None, &["BASH_ENV=/none", "ENV=/none", READ]),
        (sees, None, &["BASH_FUNC_exec%%=() {  :\n}"]),
        (sees, None, &["SHELLOPTS=errexit:pipefail", READ]),
        (sees, None, &["BASHOPTS=nullglob"]),
        ("echo traced", None, &["SHELLOPTS=xtrace"]),
        // no input is /dev/null, and an empty one a pipe at its end
        (stdin, None, &[]),
        (stdin, Some(b""), &[]),
        ("cat", Some(b"\n\n\0\x01 in"), &[]),
        ("cat", Some(&big), &[]),
        ("exec 0<&-; echo unread", Some(&big), &[]),
        ("echo no bash", None, &["PATH=/nowhere"]),
    ];
    for &(script, input, environment) in cases {
        let request = fixture.request(script, input, environment);
        // a direct start can miss, on macOS, a process that ended at once
        let direct = (0..10)
            .map(|_| fixture.ran(&request, None))
            .find(|ended| !ended.contains("Kind(NotFound)"))
            .unwrap();
        let mut told = false;
        let held = fixture.ran(
            &request,
            Some(&mut |stop| {
                told = matches!(stop, Stop::Group { .. });
                Ok(())
            }),
        );
        let input = input.map(<[u8]>::len);
        assert_eq!(held, direct, "{script}, input {input:?}, {environment:?}");
        assert!(told || !direct.starts_with("exit"), "{script}");
    }
}
