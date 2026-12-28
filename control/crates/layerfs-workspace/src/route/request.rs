//! Requests shared by host Workspace calls and Unix machine routing.
use layerfs_home::names::WorkspaceName;
use layerfs_home::reply::outcome::{refused, shell_word, with_fix};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::WorkspaceScope;
use layerfs_sandbox::route::machine::Message;
type Result<T> = std::result::Result<T, SdkRefusal>;

/// `workspace.mount(project, branch, { sandbox, host, path, name,
/// writeback, allow_other })`.
#[derive(Clone, Debug, Default)]
pub struct MountRequest {
    /// The project, `<store>/<project>`.
    pub project: String,
    /// The Sandbox's name; empty for a host mount.
    pub sandbox: String,
    /// Mount on this host, in the built-in host environment (host mode).
    pub host: bool,
    /// A host mount's folder: an existing empty directory the caller
    /// owns; with none, `<home>/sandbox/host/workspaces/<name>`.
    pub path: Option<String>,
    /// The Branch it mounts.
    pub branch: Option<String>,
    /// A name, unique in the Sandbox, which `ws` then uses (#536 C3);
    /// with none, the Branch's name made valid ([`default_name`]).
    pub name: Option<String>,
    /// Mount it with the kernel's writeback cache; the daemon refuses it
    /// `Unsupported` where it cannot serve it.
    pub writeback: bool,
    /// A host mount with `allow_other` (#1207), so identities other than
    /// the caller's (WSL's `\\wsl.localhost` server among them) enter under
    /// kernel permission checks; the daemon refuses it `Unsupported` off
    /// the `fuse-user` route or when `/etc/fuse.conf` does not allow it.
    pub allow_other: bool,
    /// End the Store's daemon in that Sandbox, closing its Workspaces, when
    /// it gave no answer in time (busy, one-root §3.4a), was started with
    /// another address or login of its Store (#1277) or, in a host mount,
    /// runs another build and serves Workspaces (§3.4).
    pub force: bool,
    /// The call's caller, kept in the Workspace's record.
    pub caller: Option<String>,
}

/// A Workspace just mounted.
pub struct Mounted {
    /// What names it from then on: `<sandbox>:<name>`.
    pub ws: String,
    /// Its side's answer.
    pub answer: SdkValue,
}

/// The name a mount gives a Workspace of Branch `branch` when the caller
/// names none (call surface 2.0): the Branch's name lowercased, each
/// character outside the Workspace name alphabet (lowercase letters,
/// digits, `_`, `.`, `-`) replaced by `-`, cut to 63 characters and `_`,
/// `.` and `-` trimmed from its ends. A Branch whose default is then empty
/// or reserved is refused `InvalidInput` with a `fix` naming `--name`; the
/// mount it repeats is of `project` into Sandbox `sandbox`.
pub fn default_name(project: &str, sandbox: &str, branch: &str) -> Result<WorkspaceName> {
    let place = format!("--sandbox {}", shell_word(sandbox));
    default_name_of((project, &place), branch, "")
}

/// [`default_name`] of a mount at `place` (`--sandbox S` or `--host`)
/// whose `fix` keeps the options `flag`.
pub(super) fn default_name_of(
    (project, place): (&str, &str),
    branch: &str,
    flag: &str,
) -> Result<WorkspaceName> {
    let mapped: String = (branch.chars())
        .map(|c| c.to_ascii_lowercase())
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '_' | '.' | '-' => c,
            _ => '-',
        })
        .take(63)
        .collect();
    let trimmed = mapped.trim_matches(|c| matches!(c, '_' | '.' | '-'));
    WorkspaceName::parse(trimmed).map_err(|_| {
        let refusal = refused(
            "InvalidInput",
            format!(
                "Branch {branch} gives no valid Workspace name ({trimmed:?}); name the Workspace \
                 with --name"
            ),
        );
        with_fix(
            refusal,
            format!(
                "layerfs workspace mount {project} {branch} {place} --name <name>{flag}",
                project = shell_word(project),
                branch = shell_word(branch)
            ),
        )
    })
}

/// `workspace.commit(ws, { message, force })`.
#[derive(Clone, Debug, Default)]
pub struct CommitRequest {
    /// The Workspace.
    pub ws: String,
    /// Its Commit message.
    pub message: Message,
    /// Publish over a moved head instead of merging; `None` when not sent.
    pub force: Option<bool>,
    /// The Commit the Branch's head must be: its id, or a prefix of 8 or
    /// more of its characters, resolved in the Store (F-hist's resolver).
    pub expected: Option<String>,
    /// Who makes the Commit (#1104).
    pub caller: Option<String>,
    /// Whether the call asked for its long form, whose `timings` a traced
    /// Commit answers (layerfs-project#343).
    pub detail: bool,
    /// The Workspaces a folder scope binds the call to (D4): the side that
    /// keeps the Workspace's record refuses any other.
    pub scope: Option<WorkspaceScope>,
}

/// `workspace.unmount(ws, { discard, force })`.
#[derive(Clone, Debug, Default)]
pub struct UnmountRequest {
    /// The Workspace.
    pub ws: String,
    /// `discard`, when sent.
    pub discard: Option<bool>,
    /// `force`, when sent.
    pub force: Option<bool>,
    /// The Workspaces a folder scope binds the call to (D4): the side that
    /// keeps the Workspace's record refuses any other.
    pub scope: Option<WorkspaceScope>,
}

/// `workspace.status(ws, { path })`.
#[derive(Clone, Debug, Default)]
pub struct StatusRequest {
    /// The Workspace.
    pub ws: String,
    /// Only the changes under this folder of the Workspace.
    pub path: Option<String>,
    /// One page of the changes from here: an earlier status's `next`.
    pub after: Option<String>,
    /// One page of at most this many overlay rows.
    pub limit: Option<i64>,
    /// The Workspaces a folder scope binds the call to (D4): the side that
    /// keeps the Workspace's record refuses any other.
    pub scope: Option<WorkspaceScope>,
}
