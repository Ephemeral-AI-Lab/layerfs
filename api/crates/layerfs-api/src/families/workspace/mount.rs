//! `workspace.mount`: mount a project's Branch in a Sandbox, or straight on
//! this host (`--host`, H-2), records layout 4: the mount starts the
//! project's Store daemon there when none runs.
#[cfg(unix)]
use crate::dispatch::guard::scope::Rule;
#[cfg(unix)]
use crate::dispatch::table::Kind::Text;
use crate::dispatch::table::Kind::{Bool, Name, Project};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;
#[cfg(unix)]
use layerfs_workspace::answers::mounted;
use layerfs_workspace::route::send::mount;
#[cfg(unix)]
use layerfs_workspace::route::send::MountRequest;

#[cfg(unix)]
const FORM: Form = Form::of(
    &["workspace", "path"],
    &[],
    &[
        "workspace",
        "path",
        "outcome",
        "branch",
        "commit",
        "base_layer",
        "root",
        "id",
        "namespace",
    ],
);

#[cfg(unix)]
/// Its table entry.
pub(crate) const CALL: Call = call(
    "workspace",
    "mount",
    &[a("project", Project), a("branch", Name)],
    &[
        opt("sandbox", Name),
        opt("host", Bool),
        opt("path", Text).redact_path(),
        opt("name", Name),
        opt("writeback", Bool),
        opt("allow_other", Bool),
        opt("force", Bool),
    ],
    "mount a project's Branch in a Sandbox, or on this host",
    run,
)
.form(&FORM)
.scoped(Rule::WorkspaceMount)
.policy(Policy::Mount("sandbox", "project"));

#[cfg(unix)]
/// Runs `workspace.mount`: the handle `<sandbox>:<name>` (`host:<name>`
/// on this host), the name the Branch's own made valid when none is
/// given; `writeback` mounts it with the kernel's writeback cache;
/// `allow_other` (#1207) mounts a host Workspace so other identities enter
/// it under kernel permission checks (WSL's `\\wsl.localhost` server, which
/// Windows programs reach it through, among them): Linux only, with
/// `--host`, and the daemon refuses it unless `/etc/fuse.conf` allows it;
/// `force` ends the Store's daemon in that Sandbox, closing its
/// Workspaces, when it gave no answer in time (busy, one-root §3.4a), was
/// started with another address or login of its Store (#1277) or, with
/// `--host`, runs another build and serves Workspaces (§3.4).
/// Exactly one of `sandbox` and `host` names where it mounts, and `path`
/// goes only with `host`: each refused `InvalidInput` before any effect.
/// So does `allow_other` without `host`; on a host that serves its
/// Workspaces over NFS (macOS) it is refused `Unsupported`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let (sandbox, host) = (text("sandbox"), args.get_bool("host"));
    let refuse = |why: &str| Err(refused("InvalidInput", why));
    match (&sandbox, host) {
        (Some(_), true) => return refuse("name either --sandbox <sandbox> or --host, not both"),
        (None, false) => {
            return refuse(
                "name where it mounts: --sandbox <sandbox> (from `layerfs sandbox create`), or --host to mount on this host",
            )
        }
        _ => {}
    }
    if !host && text("path").is_some() {
        return refuse("--path names a host mount's folder: it goes with --host");
    }
    let allow_other = args.get_bool("allow_other");
    if allow_other && !host {
        return refuse(
            "--allow-other lets other identities enter a host mount: it goes with --host",
        );
    }
    if allow_other && !cfg!(target_os = "linux") {
        return Err(refused(
            "Unsupported",
            "--allow-other is a host mount option of Linux (and WSL2), whose host mounts are FUSE: mount without it",
        ));
    }
    let request = MountRequest {
        project: text("project").unwrap_or_default(),
        sandbox: sandbox.unwrap_or_default(),
        host,
        path: text("path"),
        branch: text("branch"),
        name: text("name"),
        caller: text(crate::dispatch::CALLER),
        writeback: args.get_bool("writeback"),
        allow_other,
        force: args.get_bool("force"),
    };
    let (home, events) = context.parts();
    Ok(mounted(&mount(home, events, &request)?))
}

/// A private Windows offer. Only the long form carries its bearer path.
#[cfg(windows)]
const FORM: Form = Form::of(
    &["workspace", "namespace", "mount", "outcome", "read_only"],
    &[],
    &[
        "workspace",
        "namespace",
        "mount",
        "outcome",
        "read_only",
        "branch",
        "commit",
        "base_layer",
        "root",
        "id",
        "path",
        "port",
    ],
);

#[cfg(windows)]
pub(crate) const CALL: Call = call(
    "workspace",
    "mount",
    &[a("project", Project), a("branch", Name)],
    &[
        opt("host", Bool).required(),
        opt("writable", Bool),
        super::CONTROLLER,
    ],
    "offer a Windows UNC export (read only by default, private path in --detail)",
    run,
)
.form(&FORM)
.policy(Policy::Mount("sandbox", "project"));

#[cfg(windows)]
fn run(_: &mut Context<'_>, args: &SdkValue) -> Outcome {
    if !args.get_bool("host") {
        return Err(refused(
            "InvalidInput",
            "a native Windows export requires --host",
        ));
    }
    mount(
        args.get_text("controller").unwrap_or_default(),
        args.get_text("project").unwrap_or_default(),
        args.get_text("branch").unwrap_or_default(),
        args.get_bool("writable"),
    )
}
