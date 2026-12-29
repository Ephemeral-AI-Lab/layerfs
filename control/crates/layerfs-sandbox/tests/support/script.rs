//! Write a script, or copy a program, that a test then runs (#1368).
#![allow(dead_code)]
use std::path::Path;
use std::process::Command;

/// Write `body` to `path` with permission bits `mode`. A child `sh` writes
/// it, never a descriptor of this process: a test on another thread that
/// starts a process forks a copy of every open descriptor into its child,
/// held until that child execs, and Linux refuses to run a file that some
/// process holds open for writing (`ETXTBSY`, "Text file busy").
pub fn write(path: &Path, body: &str, mode: u32) {
    let wrote = Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$1" > "$0" && chmod "$2" "$0""#])
        .arg(path)
        .arg(body)
        .arg(format!("{mode:o}"))
        .status()
        .unwrap();
    assert!(
        wrote.success(),
        "writing the script {}: {wrote}",
        path.display()
    );
}

/// Copy the program `from` to `to`, its permission bits with it, for the
/// same reason: a child `cp` holds the new file open for writing, never this
/// process.
pub fn copy(from: &Path, to: &Path) {
    let copied = Command::new("cp")
        .arg("-p")
        .arg(from)
        .arg(to)
        .status()
        .unwrap();
    assert!(
        copied.success(),
        "copying {} to {}: {copied}",
        from.display(),
        to.display()
    );
}
