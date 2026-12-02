//! The namespaces backend's helper: one single-threaded binary with two
//! stages, so the calls that act on the calling process (`unshare`, `setns`,
//! `pivot_root`, `PR_SET_NO_NEW_PRIVS`) run in a process of their own and the
//! product crate stays free of `unsafe`.
//!
//! - `init --spec <file>`: joins the Sandbox's cgroup, creates its mount, PID
//!   and IPC namespaces, wires its own network namespace (which it holds)
//!   and starts the inner stage, which is PID 1 of them, on the machine's
//!   network.
//! - `init-inner --spec <file>`: builds the private root, pivots to it and
//!   reaps, forever, as an init process does (records layout 4: it starts
//!   no daemon). It first shares its mounts (so a daemon's later Workspace
//!   mounts reach the commands' copy) and holds a gate: on its standard
//!   input, a socket to the outer stage, it says the root is built and goes
//!   on once the outer stage answers that the commands' own mount view is
//!   made; the outer stage then writes the Sandbox's `ready` file.
//! - `daemon --spec <file> --inner <pid>:<start> --config <file> --log
//!   <file>`: starts one Store's `layerfs-daemon` as root inside a running
//!   Sandbox (its inner stage's mount, PID and IPC namespaces and its
//!   cgroup), prints its host process id and exits; the daemon's parent is
//!   inside the Sandbox's PID namespace, so the inner stage adopts and reaps
//!   it.
//! - `clear --inner <pid>:<start> <point>...`: lazily detaches the
//!   Workspace mounts a dead daemon left in a running Sandbox, in its inner
//!   stage's mount namespace (the commands' view follows), and removes
//!   their folders.
//! - `exec …`: enters a running Sandbox's namespaces (its network one
//!   included, else the command never runs), becomes the requested
//!   nonroot identity with no-new-privs and runs one command under the
//!   filter that refuses it a user namespace (the library's audited
//!   `backend/namespaces/seccomp.rs`).
#![deny(unsafe_code)]

#[cfg(target_os = "linux")]
mod clear;
#[cfg(target_os = "linux")]
mod daemon;
#[cfg(target_os = "linux")]
mod exec;
#[cfg(target_os = "linux")]
mod init;
#[cfg(target_os = "linux")]
mod netns;
#[cfg(target_os = "linux")]
mod root;

#[cfg(target_os = "linux")]
fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("layerfs-sandbox-helper: {error}");
            std::process::exit(EXIT_FAILURE);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("layerfs-sandbox-helper: the namespaces Sandbox runtime is Linux only");
    std::process::exit(125);
}

/// A stage's own failure; a command's exit code is never this.
#[cfg(target_os = "linux")]
const EXIT_FAILURE: i32 = 125;

#[cfg(target_os = "linux")]
fn run() -> Result<i32, String> {
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let (stage, rest) = arguments.split_first().ok_or(USAGE)?;
    match stage.to_str() {
        Some("init") => init::outer(spec(rest)?),
        Some("init-inner") => init::inner(spec(rest)?),
        Some("daemon") => daemon::run(rest),
        Some("clear") => clear::run(rest),
        Some("exec") => exec::run(rest),
        _ => Err(USAGE.to_owned()),
    }
}

/// `--spec <file>`, the only argument of either init stage.
#[cfg(target_os = "linux")]
fn spec(arguments: &[std::ffi::OsString]) -> Result<&std::path::Path, String> {
    match arguments {
        [flag, path] if flag == "--spec" => Ok(std::path::Path::new(path)),
        _ => Err(USAGE.to_owned()),
    }
}

#[cfg(target_os = "linux")]
const USAGE: &str = "usage: layerfs-sandbox-helper init|init-inner --spec <file> | daemon \
                     --spec <file> --inner <pid>:<start> --config <file> --log <file> | clear \
                     --inner <pid>:<start> <point>… | exec \
                     --init <pid> --cgroup <dir> [--command-cgroup <dir>] [--trace <file>] \
                     [--runtime <dir>] [--image-env <file>] [--stdin inherit] --uid <uid> \
                     --gid <gid> --cwd <dir> -- <command> …";
