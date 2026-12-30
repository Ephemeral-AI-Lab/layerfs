//! A standard stream that is closed, full, or whose reader has gone
//! (`| head -1`, `>&-`) never panics the CLI. What each exits with is the
//! documented policy, pinned here so a change to it is a decision: a closed
//! stdout is not an error (the runtime reopens it on /dev/null, exit 0); a
//! stdout that fails while printing exits 125, though the call was made;
//! a stderr that fails loses its line and the exit code stays the outcome's.
use crate::common;
use common::{failing_sinks, finish, layerfs, tempdir, text};
#[cfg(unix)]
use common::{run, LAYERFS};
#[cfg(unix)]
use std::process::Command;
use std::process::Stdio;

fn no_panic(stderr: &[u8]) {
    let stderr = text(stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn a_closed_stdout_is_not_an_error() {
    let home = tempdir("closed-out");
    let script = format!("exec '{LAYERFS}' store list >&-");
    let out = run(Command::new("sh")
        .args(["-c", &script])
        .env("LAYERFS_ROOT", crate::root::root_of(&home)));
    assert_eq!(out.status.code(), Some(0), "{:?}", out.stderr);
    assert!(out.stderr.is_empty(), "{:?}", out.stderr);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_stdout_that_cannot_be_written_exits_125_without_panicking() {
    let home = tempdir("broken-out");
    for (what, words) in [
        #[cfg(unix)]
        ("store list", &["store", "list"][..]),
        #[cfg(unix)]
        ("store list --text", &["store", "list", "--text"]),
        #[cfg(unix)]
        ("home doctor", &["home", "doctor"]),
        #[cfg(windows)]
        ("home get", &["home", "get"][..]),
        #[cfg(windows)]
        ("home get --text", &["home", "get", "--text"]),
        ("help", &["help"]),
        ("help family", &["help", "store"]),
        #[cfg(unix)]
        ("help call", &["help", "store", "get"]),
        #[cfg(windows)]
        ("help call", &["help", "store", "create"]),
        #[cfg(unix)]
        ("help machine doctor", &["help", "machine", "doctor"]),
        ("--version", &["--version"]),
    ] {
        for (sink, stdout) in failing_sinks(what) {
            let child = layerfs(&home, words)
                .stdout(stdout)
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let out = finish(child);
            assert_eq!(out.status.code(), Some(125), "{what} on {sink}");
            no_panic(&out.stderr);
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_stderr_that_cannot_be_written_keeps_the_outcomes_code() {
    let home = tempdir("broken-err");
    for (what, words, code) in [
        #[cfg(unix)]
        ("a refusal", &["store", "get", "nope"][..], 125),
        #[cfg(windows)]
        (
            "a refusal",
            &["branch", "fork", "nope/web", "work"][..],
            125,
        ),
        #[cfg(unix)]
        ("a wrong command line", &["store", "get"], 2),
        #[cfg(windows)]
        ("a wrong command line", &["store", "create"], 2),
        ("a wrong command", &["nope", "x"], 2),
        ("unknown help", &["help", "nope"], 2),
    ] {
        for (sink, stderr) in failing_sinks(what) {
            let child = layerfs(&home, words)
                .stdout(Stdio::piped())
                .stderr(stderr)
                .spawn()
                .unwrap();
            let out = finish(child);
            assert_eq!(out.status.code(), Some(code), "{what} on {sink}");
            assert!(out.stdout.is_empty(), "{what}: {:?}", out.stdout);
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}
