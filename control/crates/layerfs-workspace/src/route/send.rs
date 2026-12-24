//! The `workspace` family: each call goes to its Sandbox's machine, or,
//! for a Sandbox whose daemon this host reaches (#535 G4), straight to its
//! daemon; an exec always runs through the Sandbox's runtime, in its
//! machine. A mount names its project and starts that Store's daemon in
//! the Sandbox when none runs there (records layout 4).
use layerfs_home::names::{WorkspaceAt, WorkspaceName, WorkspaceRef};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{refused, with_fix, Outcome, NEXT};
use layerfs_machine::route::Unreached;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::family::sandbox_of;
use layerfs_sandbox::record::{SandboxRecord, WorkspaceRecord};
use layerfs_sandbox::route::direct;
use layerfs_sandbox::route::machine::send::{on_machine, reach, Asked};
use layerfs_sandbox::route::machine::{Call, Message};
use std::path::{Path, PathBuf};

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
fn default_name_of(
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
    /// The project a folder scope binds the call to (D4): the side that
    /// keeps the Workspace's record refuses one of another project.
    pub scope: Option<String>,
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
    /// The project a folder scope binds the call to (D4): the side that
    /// keeps the Workspace's record refuses one of another project.
    pub scope: Option<String>,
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
    /// The project a folder scope binds the call to (D4): the side that
    /// keeps the Workspace's record refuses one of another project.
    pub scope: Option<String>,
}

/// The Branch name a fix forks from main in `project`: `work`, or the first
/// of `work-2`, `work-3`, ... that no Branch has, read from one page of the
/// project's Branches whose names start with `work`. `work` when that page
/// cannot be read.
fn unused_work(home: &Path, events: &mut Events<'_>, project: &str) -> String {
    use layerfs_store::data::{Names, StoreOp};
    const PAGE: i64 = 1000;
    let names = Names {
        prefix: Some("work"),
        exclude_prefix: None,
        after: None,
    };
    let op = StoreOp::Branches { names, limit: PAGE };
    let listed = layerfs_store::admin::route::resolve::target(home, project).and_then(|target| {
        layerfs_store::admin::route::call::store_call(home, events, &target, &op)
    });
    let taken: Vec<String> = match listed.as_ref().ok().and_then(|page| page.get("items")) {
        Some(SdkValue::List(items)) => (items.iter())
            .filter_map(|item| item.get_text("branch").map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    (1..)
        .map(|n| match n {
            1 => "work".to_owned(),
            n => format!("work-{n}"),
        })
        .find(|name| !taken.contains(name))
        .unwrap_or_default()
}

/// A Workspace of the project in the Sandbox, named `ws` from then on.
/// Under the home and Sandbox locks, before any effect: the Store may be
/// used (`unblocked`), a daemon of it may run on the Sandbox's machine
/// (`store_allowed`), a writeback mount is refused `Unsupported` where the
/// Sandbox's route serves NFS (Phase B), and the Store's daemon entry is
/// written `starting` when the Sandbox has none (D6), so a Store in-use
/// check sees it from then on. The answer marks it started; a refusal after
/// placement (`daemon: true`) too; `Unknown` leaves it starting; any other
/// refusal drops the entry this mount added.
pub fn mount(home: &Path, events: &mut Events<'_>, request: &MountRequest) -> Result<Mounted> {
    let home = home.to_path_buf();
    let project = request.project.as_str();
    let branch = request.branch.as_deref().unwrap_or("");
    // every suggested mount keeps the caller's writeback and allow_other
    // choices
    let flag = match (request.writeback, request.allow_other) {
        (false, false) => "",
        (true, false) => " --writeback",
        (false, true) => " --allow-other",
        (true, true) => " --writeback --allow-other",
    };
    // a host mount (H-2): its refusals before any effect, then the
    // built-in environment, made on first use
    let target = match request.host {
        true => host_target(request)?,
        false => None,
    };
    let name = match request.host {
        true => layerfs_home::names::HOST_ENVIRONMENT,
        false => request.sandbox.as_str(),
    };
    let place = match request.host {
        true => "--host".to_owned(),
        false => format!("--sandbox {}", shell_word(name)),
    };
    if branch == "main" {
        // main is the project's line of Layers, not a Branch (#535 terminal pass)
        let refusal = refused(
            "InvalidInput",
            "main is the project's published line, not a Branch, and is not mounted: fork a Branch from it and mount that",
        );
        // a runnable line (RC-4): fork a Branch no other has the name of
        // from main, then mount it
        let work = unused_work(&home, events, project);
        return Err(with_fix(
            refusal,
            format!(
                "layerfs branch fork {project} {work} && layerfs workspace mount {project} {work} {place}{flag}",
                project = shell_word(project),
            ),
        ));
    }
    // a name, unique in the Sandbox, which `ws` then uses (#536 C3); by
    // default the Branch's own, made valid
    let named = match &request.name {
        Some(text) => WorkspaceName::parse(text)?,
        None => default_name_of((project, &place), branch, flag)?,
    };
    if request.host {
        // the project and where its Store's daemon may run, read before
        // the host environment is made
        let target = layerfs_store::admin::route::resolve::target(&home, project)?;
        let machine = layerfs_home::names::HOST_MACHINE;
        layerfs_sandbox::lifecycle::store_allowed(&home, machine, &target)?;
        layerfs_sandbox::lifecycle::ensure_host(
            &home,
            events,
            layerfs_sandbox::route::machine::dispatch::unclosing,
        )?;
    }
    layerfs_sandbox::family::settle_dead_any(&home, name)?;
    let record = sandbox_of(&home, name)?;
    // refused while a live create or remove holds the Sandbox, or an
    // incomplete create left it without a runtime
    record.free()?;
    if record.id().is_none() {
        return Err(layerfs_sandbox::family::incomplete_create_refusal(
            name, None,
        ));
    }
    if let Ok(project_ref) = layerfs_home::names::ProjectRef::parse(project) {
        layerfs_store::admin::record::settle::settle_dead(&home, project_ref.store.as_str())?;
    }
    let (store, dial_revision, k, added) = {
        let _lock = layerfs_home::lock::home::take(&home)?;
        let target = layerfs_store::admin::route::resolve::target(&home, project)?;
        target.record.unblocked()?;
        let _sandbox = layerfs_sandbox::record::lock(&home, name)?;
        let record = sandbox_of(&home, name)?;
        record.free()?;
        if record.id().is_none() {
            return Err(layerfs_sandbox::family::incomplete_create_refusal(
                name, None,
            ));
        }
        layerfs_sandbox::lifecycle::store_allowed(&home, record.machine(), &target)?;
        if request.writeback && record.route() == Some("nfs") {
            return Err(refused(
                "Unsupported",
                format!(
                    "Sandbox {name} serves its Workspaces over NFS, which has no kernel writeback cache: mount without --writeback"
                ),
            ));
        }
        let k = layerfs_sandbox::lifecycle::workspaces_k(&home, &record)?;
        let added = record.daemon_of(&target.store).is_none();
        if added {
            let entry = layerfs_sandbox::record::DaemonEntry::starting(&target.store, k);
            record.with_daemon_entry(entry).write(&home)?;
        }
        let dial_revision = target.record.dial_revision().map(str::to_owned);
        (target.store, dial_revision, k, added)
    };
    let call = Call::Mount {
        branch: request.branch.clone(),
        name: Some(named.as_str().to_owned()),
        writeback: request.writeback,
        allow_other: request.allow_other,
        workspaces: Some(k),
        target,
        force: request.force,
        caller: request.caller.clone(),
    };
    // a daemon that gave no answer in time (one-root §3.4a): the same
    // mount again is the fix; its message says `--force` closes them
    let retry = format!(
        "layerfs workspace mount {project} {branch} {place} --name {named}{flag}",
        project = shell_word(project),
        branch = shell_word(branch),
        named = shell_word(&named)
    );
    let taken = |refusal: SdkRefusal| match refusal.code.as_str() {
        "Busy" if refusal.detail.get_bool("unanswered") => with_fix(refusal, retry),
        "Exists" if refusal.detail.get_text("fix").is_none() => with_fix(
            refusal,
            format!(
                "layerfs workspace mount {project} {branch} {place} --name {named}-2{flag}",
                project = shell_word(project),
                branch = shell_word(branch),
                named = shell_word(&named)
            ),
        ),
        _ => refusal,
    };
    let asked = Asked {
        call,
        message: Message::Absent,
        image: None,
        start: None,
        project: Some(project.to_owned()),
        scope: None,
    };
    let mounted = on_machine(&home, events, &record, asked, crate::route::dispatch::call);
    // the Store's daemon entry, as the answer says (D6)
    {
        let _lock = layerfs_home::lock::home::take(&home)?;
        let _sandbox = layerfs_sandbox::record::lock(&home, name)?;
        if let Some(now) = layerfs_sandbox::record::SandboxRecord::read(&home, name)? {
            let (runs, placed) = daemon_after(&mounted);
            let dials = dial_revision.as_deref().filter(|_| placed);
            if let Some(settled) = now.after_mount(&store, k, (runs, added), dials) {
                settled.write(&home)?;
            }
        }
    }
    let mounted = mounted.map_err(taken)?;
    let ws = WorkspaceRef {
        sandbox: name.to_owned(),
        at: WorkspaceAt::Name(named),
    };
    layerfs_home::log::calls::note_workspace(&ws.to_string());
    if let Some(id) = mounted.get_text("id") {
        layerfs_home::log::calls::note_workspace_id(id);
    }
    Ok(Mounted {
        ws: ws.to_string(),
        answer: mounted,
    })
}

/// What a mount's answer says of its Store's daemon in the Sandbox: whether
/// one runs (`None`: not known), and whether it is known to dial the address
/// and login this mount carried, since the mount was placed on it. A refusal
/// says the second only in so many words (`detail.placed`): one that left a
/// daemon as it was, not ended or not asked, also says that one runs.
#[doc(hidden)]
pub fn daemon_after(mounted: &std::result::Result<SdkValue, SdkRefusal>) -> (Option<bool>, bool) {
    match mounted {
        Ok(_) => (Some(true), true),
        Err(refusal) => {
            let runs = match refusal.detail.get_bool("daemon") {
                true => Some(true),
                false if refusal.code == "Unknown" => None,
                false => Some(false),
            };
            let placed = layerfs_sandbox::route::place::PLACED;
            (runs, refusal.detail.get_bool(placed))
        }
    }
}

/// A host mount's refusals, each before any effect (H-2, §7), and its
/// `--path` as the absolute folder the daemon mounts at: host mode runs on
/// macOS and Linux only, as an ordinary user; a writeback mount is refused
/// where the host serves NFS (macOS); `--path` must be an existing empty
/// directory this user owns.
fn host_target(request: &MountRequest) -> Result<Option<String>> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err(refused(
            "Unsupported",
            "--host mounts on this host's own OS, which this build runs on macOS and Linux only: mount in a Sandbox with --sandbox",
        ));
    }
    if layerfs_home::lock::flock::euid() == 0 {
        return Err(refused(
            "Unsupported",
            "--host runs a Workspace's daemon and commands as the calling user, never as root: mount as an ordinary user, or in a Sandbox with --sandbox",
        ));
    }
    if request.writeback && cfg!(target_os = "macos") {
        return Err(refused(
            "Unsupported",
            "this host serves its Workspaces over NFS, which has no kernel writeback cache: mount without --writeback",
        ));
    }
    let Some(path) = request.path.as_deref() else {
        return Ok(None);
    };
    let wrong = |why: &str| refused("InvalidInput", format!("--path {path} {why}"));
    let real = std::fs::canonicalize(path)
        .map_err(|error| wrong(&format!("cannot be resolved: {error}")))?;
    let metadata = std::fs::metadata(&real).map_err(|error| wrong(&error.to_string()))?;
    if !metadata.is_dir() {
        return Err(wrong("is not a directory"));
    }
    if std::os::unix::fs::MetadataExt::uid(&metadata) != layerfs_home::lock::flock::euid() {
        return Err(wrong("is not a directory you own"));
    }
    let mut entries = std::fs::read_dir(&real).map_err(|error| wrong(&error.to_string()))?;
    if entries.next().is_some() {
        return Err(wrong(
            "is not empty: a Workspace mounts at an empty directory",
        ));
    }
    let text = real.to_str().ok_or_else(|| wrong("is not UTF-8"))?;
    Ok(Some(text.to_owned()))
}

/// The Workspace `ws` names, as every call but mount starts: the home, the
/// Sandbox's record, the Workspace's path (or name), the directory an exec
/// on a Sandbox this host reaches runs in, and whether it reaches the
/// Sandbox's daemon.
pub(crate) struct At {
    pub(crate) home: PathBuf,
    pub(crate) record: SandboxRecord,
    pub(crate) path: String,
    pub(crate) directory: Option<String>,
    pub(crate) forwarded: bool,
    /// The Workspace's record in the home, for an exec or a cancel on a
    /// Sandbox this host reaches: this home keeps the command's record too.
    pub(crate) workspace: Option<WorkspaceRecord>,
    /// The project a folder scope binds the call to (D4).
    pub(crate) scope: Option<String>,
}

/// Starts a call on `ws`: a status (`reads`) is not refused while an
/// intent holds the Sandbox; an exec (`exec`) on a Sandbox whose daemon
/// this host reaches has its directory checked here. `scope` is the
/// project a folder scope binds it to (D4), sent to the worker that keeps
/// its record.
pub(crate) fn at(
    home: &Path,
    ws: &str,
    (reads, exec): (bool, bool),
    scope: Option<&str>,
) -> Result<At> {
    let home = home.to_path_buf();
    let ws = WorkspaceRef::parse(ws)?;
    // every Workspace has a name: the path form of the handle is gone
    // (call surface 2.0)
    if let WorkspaceAt::Path(path) = &ws.at {
        return Err(refused(
            "InvalidInput",
            format!(
                "a Workspace is <sandbox>:<name>, not the path {path}; `layerfs workspace list \
                 --sandbox {}` lists the names",
                ws.sandbox
            ),
        ));
    }
    if !reads {
        layerfs_sandbox::family::settle_dead_any(&home, &ws.sandbox)?;
    }
    let record = sandbox_of(&home, &ws.sandbox)?;
    // a status only reads; every other call settles dead remove ops first
    // and refuses a live op or an incomplete create
    if !reads {
        record.free()?;
        if record.id().is_none() {
            return Err(layerfs_sandbox::family::incomplete_create_refusal(
                &ws.sandbox,
                None,
            ));
        }
    }
    // a path, or a name the Sandbox's side resolves to its path
    let mut path = ws.at.as_str().to_owned();
    let (mut directory, mut workspace) = (None, None);
    let forwarded = direct::forwarded(&record);
    // an exec runs through the Sandbox's runtime, in its machine, even when
    // this host reaches its daemon: its directory is checked here, where
    // its Workspace records are (#535 G4)
    if forwarded && exec {
        let (found, kept) = crate::route::direct::exec_directory(&home, &record, ws.at.as_str())?;
        if let Some(id) = kept.id() {
            layerfs_home::log::calls::note_workspace_id(id);
        }
        path = found;
        directory = Some(path.clone());
        workspace = Some(kept);
    }
    layerfs_home::log::calls::note_workspace(&ws.to_string());
    layerfs_home::log::calls::note_sandbox(record.name());
    Ok(At {
        home,
        record,
        path,
        directory,
        forwarded,
        workspace,
        scope: scope.map(str::to_owned),
    })
}

/// Runs `call` with `message` on the Workspace: straight to its daemon
/// when this host reaches it, else through its machine.
fn changing(events: &mut Events<'_>, at: At, call: Call, message: Message) -> Outcome {
    match at.forwarded {
        true => crate::route::direct::call(&at.home, events, &at.record, call, message),
        false => on_machine(
            &at.home,
            events,
            &at.record,
            Asked {
                call,
                message,
                image: None,
                start: None,
                project: None,
                scope: at.scope.clone(),
            },
            crate::route::dispatch::call,
        ),
    }
}

/// `workspace.commit`: the Workspace's changes as one Commit.
pub fn commit(home: &Path, events: &mut Events<'_>, request: &CommitRequest) -> Outcome {
    let at = at(home, &request.ws, (false, false), request.scope.as_deref())?;
    let call = Call::Commit {
        path: Some(at.path.clone()),
        force: request.force,
        expected: request.expected.clone(),
        caller: request.caller.clone(),
        detail: request.detail,
    };
    changing(events, at, call, request.message.clone())
}

/// A refused `workspace.unmount` of `ws` with its `fix`. Uncommitted changes
/// (`Dirty`): committing them is the fix that keeps them, replacing any fix
/// the refusal brought. A write refused at
/// write-out that no Commit has reported (phase `unmount:writeback`): the
/// Commit reports it, and the unmount can follow; discard drops it. A
/// process that holds the mount (`Busy` at phase `unmount:kernel`): see
/// [`held_fix`]. `discard` is whether the refused call discarded; `nfs`
/// whether the Workspace's Sandbox serves it over NFS (its record's route).
pub fn unmount_fix(refusal: SdkRefusal, ws: &str, discard: bool, nfs: bool) -> SdkRefusal {
    let ws = shell_word(ws);
    let commit = format!("layerfs workspace commit {ws}");
    if refusal.code == "Dirty" {
        return with_fix(refusal, commit);
    }
    match refusal.detail.get_text("phase") {
        Some("unmount:writeback") => {
            let discard = format!("layerfs workspace unmount {ws} --discard");
            let fix =
                format!("{commit} # reports it once; then unmount. To drop it instead: {discard}");
            with_fix(refusal, fix)
        }
        Some("unmount:kernel") if refusal.code == "Busy" => held_fix(refusal, &ws, discard, nfs),
        _ => refusal,
    }
}

/// A Workspace a process holds, with its `fix`; `ws` is already a shell
/// word. Tell the user that a process holds the mount directory (naming any
/// processes already detected), how to inspect with `lsof +D <path>`, and to
/// exit or close it and retry. Over NFS (macOS) `--discard --force` is a last
/// resort that ends the Workspace immediately, leaves the holding process
/// running, and drops all uncommitted changes, including any written after
/// this refusal. Over FUSE the kernel refuses the forced detach while the
/// holder lives, and without an abort control the forced attempt keeps the
/// Workspace retained, so the fix names no `--force`.
fn held_fix(mut refusal: SdkRefusal, ws: &str, discard: bool, nfs: bool) -> SdkRefusal {
    let commit = format!("layerfs workspace commit {ws}");
    let next = refusal.detail.get(NEXT);
    let path = next.and_then(|map| map.get_text("path"));
    let holders: Vec<&str> = match next.and_then(|map| map.get("holders")) {
        Some(SdkValue::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                SdkValue::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let place = path.unwrap_or("the mount folder");
    let check_path = path.map(shell_word).unwrap_or_else(|| "<path>".to_owned());
    let inspect = format!("lsof +D {check_path}");
    let held_by = match holders.is_empty() {
        true => String::new(),
        false => format!("; held by: {}", holders.join(", ")),
    };
    let retry = match discard {
        true => format!("layerfs workspace unmount {ws} --discard"),
        false => format!("layerfs workspace unmount {ws}"),
    };
    if nfs {
        let force = format!("layerfs workspace unmount {ws} --discard --force");
        refusal.message.push_str(&format!(
            "; a process is holding {place} (an open file, editor, or a shell in that folder{held_by}); \
             inspect with `{inspect}`, exit or close it, then retry `{retry}`; \
             as a last resort, `{force}` ends the Workspace immediately, leaves the holding process running, \
             and drops all uncommitted changes, including any written after this refusal"
        ));
        let fix = match discard {
            true => format!(
                "{retry} # after exiting processes holding {check_path} (check: {inspect}); \
                 last resort (drops all uncommitted changes): {force}"
            ),
            false => format!(
                "{retry} # after exiting processes holding {check_path} (check: {inspect}; \
                 commit first to keep changes: {commit}); \
                 last resort (drops all uncommitted changes): {force}"
            ),
        };
        return with_fix(refusal, fix);
    }
    refusal.message.push_str(&format!(
        "; a process is holding {place} (an open file, editor, or a shell in that folder{held_by}); \
         inspect with `{inspect}`, exit or close it, then unmount again: \
         a forced unmount cannot end the Workspace while it runs"
    ));
    let fix = match discard {
        true => format!(
            "{retry} # once processes holding {check_path} have stopped (check: {inspect})"
        ),
        false => format!(
            "{commit} # keeps the changes; once processes holding {check_path} have stopped (check: {inspect}): {retry}"
        ),
    };
    with_fix(refusal, fix)
}

/// `workspace.unmount`: the Workspace's terminal unmount. On a Sandbox
/// this host reaches directly, this home keeps the Workspace's command
/// records: they are settled here first (refused `Busy`, or cancelled with
/// `force`); every other side settles its own.
pub fn unmount(home: &Path, events: &mut Events<'_>, request: &UnmountRequest) -> Outcome {
    let at = at(home, &request.ws, (false, false), request.scope.as_deref())?;
    if at.forwarded {
        let dir = at.record.dir(&at.home);
        let by_path = at.path.starts_with('/');
        let kept =
            (layerfs_sandbox::record::discovery::workspaces(&dir)?.into_iter()).find(|(_, w)| {
                match by_path {
                    true => w.path() == Some(at.path.as_str()),
                    false => w.name() == Some(at.path.as_str()),
                }
            });
        if let Some(id) = kept.as_ref().and_then(|(_, w)| w.id()) {
            let force = request.force == Some(true);
            layerfs_sandbox::exec::remote::settle(events, (&at.home, &at.record), Some(id), force)?;
        }
    }
    let call = Call::Unmount {
        path: Some(at.path.clone()),
        discard: request.discard,
        force: request.force,
    };
    let discard = request.discard == Some(true);
    let nfs = at.record.route() == Some("nfs");
    changing(events, at, call, Message::Absent)
        .map_err(|refusal| unmount_fix(refusal, &request.ws, discard, nfs))
}

/// `workspace.status`: the Workspace's state; it starts no machine (P4).
pub fn status(home: &Path, events: &mut Events<'_>, request: &StatusRequest) -> Outcome {
    let at = at(home, &request.ws, (true, false), request.scope.as_deref())?;
    let call = Call::Status {
        path: Some(at.path.clone()),
        under: request.path.clone(),
        after: request.after.clone(),
        limit: request.limit,
    };
    if at.forwarded {
        return crate::route::direct::call(&at.home, events, &at.record, call, Message::Absent);
    }
    let asked = Asked {
        scope: at.scope.clone(),
        ..Asked::from(call)
    };
    reach(
        &at.home,
        events,
        &at.record,
        asked,
        crate::route::dispatch::call,
    )
    .unwrap_or_else(|Unreached(why)| Err(why))
}
