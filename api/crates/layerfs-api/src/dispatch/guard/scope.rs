//! Folder scope (#521 P13, ported into the library by O32): a client option
//! of every front end, `{ project, folder, branch? }`. It is bound to one
//! project, as #521's scoped client was: every call it allows names that
//! project, or a Sandbox of it. It allows only the calls it covers (an
//! allow list): the `file` calls, `branch` list, get, fork, merge and
//! publish, and the `workspace` calls; every other call is refused, history
//! calls included. Each table entry says which [`Rule`] it falls under, so
//! no call name is written here. Paths must be canonical and beneath `folder`; Branch
//! names are relative to the `branch` namespace and composed as
//! `<branch>.<name>`. A scope guards calls; it is not filesystem isolation
//! (a command can still `cd` anywhere in the mounted tree). Every refusal
//! comes before dispatch.
use crate::dispatch::table::Call;
use layerfs_home::disk::with_field;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::WorkspaceScope;
use std::path::Path;

/// The argument a scoped `branch.list`, and a scoped call on a Workspace,
/// carries to its family: the Branch namespace, which only a scope sets
/// (the table has no such argument).
pub const NAMESPACE: &str = "namespace";

/// The argument a scoped call on a Workspace carries to its family: the
/// scope's project, which only a scope sets. A machine's worker keeps the
/// Workspace records of its Sandboxes and refuses a Workspace of another
/// project, or on a Branch outside [`NAMESPACE`], there, before any effect
/// (records layout 4, D4).
pub const IN_PROJECT: &str = "in_project";

/// The Workspaces a scope binds a call to, from the [`IN_PROJECT`] and
/// [`NAMESPACE`] it set in `args`; `None` for a call with no scope.
pub(crate) fn bound_workspaces(args: &SdkValue) -> Option<WorkspaceScope> {
    Some(WorkspaceScope {
        project: args.get_text(IN_PROJECT)?.to_owned(),
        namespace: args.get_text(NAMESPACE).map(str::to_owned),
    })
}

/// Set only when the scope has already split unified text for path checks.
pub(crate) const UNIFIED_PATCH: &str = "unified_patch";

/// The minimum directory a scoped file write may create.
pub const FILE_PARENT_FLOOR: &str = "file_parent_floor";

/// What a folder scope does with one call; its table entry says which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// Not covered: refused, naming the call. Stores, machines, backups,
    /// projects, Sandboxes, and the GC calls, which retire or compact a
    /// whole entity and never one folder (§10).
    Outside,
    /// A history call: refused as `history`.
    History,
    /// A `file` call: its project is the scope's, each of these path
    /// arguments is beneath the folder, and its Branch and Commit
    /// references are composed.
    File(&'static [&'static str]),
    /// `file.apply`: a `file` call whose paths are in its `changes`.
    FileChanges,
    /// The Branches of the scope's namespace.
    BranchList,
    /// A fork inside the namespace.
    BranchFork,
    /// A merge inside the namespace.
    BranchMerge,
    /// One Branch of the namespace, answered by its name relative to it.
    BranchGet,
    /// One Branch of the namespace, published.
    BranchPublish,
    /// A mount of the namespace's `main` of the scope's project, in any
    /// Sandbox (records layout 4: a Sandbox is bound to no project), never
    /// with `force`, which closes Workspaces of others.
    WorkspaceMount,
    /// A command, started in the scope's folder of its Workspace or a `cwd` inside it.
    WorkspaceExec,
    /// Any other call on a Workspace of the project and, with a namespace,
    /// on a Branch of it.
    Workspace,
}

/// A checked scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    /// The one project, `<store>/<project>`, the scope is bound to.
    pub project: String,
    /// A canonical project-root absolute path.
    pub folder: String,
    /// A Branch namespace prefix, when given.
    pub branch: Option<String>,
}

fn out(kind: &str) -> SdkRefusal {
    refused("InvalidInput", format!("out of scope: {kind}"))
}

fn history_name(name: &str) -> bool {
    let b = name.as_bytes();
    let edge = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    (1..=63).contains(&b.len())
        && edge(&b[0])
        && edge(&b[b.len() - 1])
        && b.iter().all(|c| edge(c) || b"_.-".contains(c))
}

fn canonical(path: &str) -> bool {
    path == "/"
        || (path.starts_with('/')
            && !path[1..]
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == ".."))
}

impl Scope {
    /// Checks `{ project, folder, branch? }`.
    pub fn parse(value: &SdkValue) -> Result<Self, SdkRefusal> {
        let SdkValue::Map(fields) = value else {
            return Err(refused(
                "InvalidInput",
                "scope must be { project, folder, branch? }",
            ));
        };
        if let Some((name, _)) = fields
            .iter()
            .find(|(n, _)| !matches!(n.as_str(), "project" | "folder" | "branch"))
        {
            return Err(refused(
                "InvalidInput",
                format!("unknown scope option `{name}`"),
            ));
        }
        let project = value
            .get_text("project")
            .filter(|p| layerfs_home::names::project(p).is_ok())
            .ok_or_else(|| {
                refused(
                    "InvalidInput",
                    "scope.project must name its project, <store>/<project>",
                )
            })?;
        let folder = value
            .get_text("folder")
            .filter(|f| canonical(f))
            .ok_or_else(|| {
                refused(
                    "InvalidInput",
                    "scope.folder must be a canonical project-root absolute path",
                )
            })?;
        let branch = match value.get("branch") {
            None | Some(SdkValue::Null) => None,
            Some(SdkValue::Text(b)) if history_name(b) => Some(b.clone()),
            Some(_) => {
                return Err(refused(
                    "InvalidInput",
                    "scope.branch must be a slash-free Branch namespace",
                ))
            }
        };
        Ok(Self {
            project: project.to_owned(),
            folder: folder.to_owned(),
            branch,
        })
    }

    fn inside(&self, path: &str) -> bool {
        canonical(path)
            && (self.folder == "/"
                || path == self.folder
                || path.starts_with(&format!("{}/", self.folder)))
    }

    fn compose(&self, name: &str) -> Result<String, SdkRefusal> {
        let prefix = self.branch.as_deref().ok_or_else(|| out("branch"))?;
        let composed = format!("{prefix}.{name}");
        if history_name(name) && history_name(&composed) {
            Ok(composed)
        } else {
            Err(out("branch"))
        }
    }

    /// A Commit id stays as it is; a Branch name is composed.
    fn reference(&self, name: &str) -> Result<String, SdkRefusal> {
        if crate::dispatch::run::call_log::is_id(name) {
            Ok(name.to_owned())
        } else {
            self.compose(name)
        }
    }

    /// A search cursor can restore a primary path and additional paths.
    fn check_search_cursor(&self, call: &Call, args: &SdkValue) -> Result<bool, SdkRefusal> {
        let Some(cursor) = args.get_text("cursor") else {
            return Ok(false);
        };
        let cursor = layerfs_home::reply::cursor::resume(&call.name(), cursor, &[])?;
        let additional = match cursor.get("paths") {
            SdkValue::List(paths)
                if paths
                    .iter()
                    .all(|path| matches!(path, SdkValue::Text(path) if self.inside(path))) =>
            {
                !paths.is_empty()
            }
            SdkValue::Null => false,
            _ => return Err(out("path")),
        };
        match cursor.get("path") {
            SdkValue::Text(path) if self.inside(&path) => Ok(true),
            SdkValue::Null if additional || self.folder == "/" => Ok(true),
            _ => Err(out("path")),
        }
    }

    /// The Workspaces this scope holds.
    fn workspaces(&self) -> WorkspaceScope {
        WorkspaceScope {
            project: self.project.clone(),
            namespace: self.branch.clone(),
        }
    }

    /// `args` of a call on a Workspace, with what [`bound_workspaces`] reads.
    fn bind(&self, args: SdkValue) -> SdkValue {
        let args = with_field(args, IN_PROJECT, SdkValue::text(&self.project));
        match &self.branch {
            Some(namespace) => with_field(args, NAMESPACE, SdkValue::text(namespace)),
            None => args,
        }
    }

    /// The arguments of `call` under this scope, or its refusal.
    pub fn apply(&self, call: &Call, args: SdkValue) -> Result<SdkValue, SdkRefusal> {
        let mut args = args;
        let set = |args: &mut SdkValue, field: &str, value: String| {
            *args = with_field(std::mem::take(args), field, SdkValue::Text(value));
        };
        // the project of every `file` and `branch` call is the scope's
        let bound = |args: &SdkValue| match args.get_text("project") {
            Some(project) if project == self.project => Ok(()),
            _ => Err(out("project")),
        };
        match call.scope {
            Rule::History => return Err(out("history")),
            Rule::Outside => return Err(out(&call.name())),
            Rule::File(_) | Rule::FileChanges => {
                bound(&args)?;
                let paths = match call.scope {
                    Rule::File(paths) => paths,
                    _ => &[],
                };
                let extra = match args.get("paths").filter(|_| paths.contains(&"paths")) {
                    Some(SdkValue::List(extra)) => {
                        if !extra
                            .iter()
                            .all(|path| matches!(path, SdkValue::Text(path) if self.inside(path)))
                        {
                            return Err(out("path"));
                        }
                        !extra.is_empty()
                    }
                    Some(SdkValue::Null) | None => false,
                    Some(_) => return Err(out("path")),
                };
                let resumed = paths.contains(&"paths") && self.check_search_cursor(call, &args)?;
                for field in paths.iter().filter(|field| **field != "paths") {
                    // an optional folder left off (`file glob`, `file
                    // grep`) is the scope's folder, not `/`
                    let optional = call.arg(field).is_some_and(|arg| arg.optional);
                    if optional && args.get(field).is_none_or(|value| *value == SdkValue::Null) {
                        if extra || resumed {
                            continue;
                        }
                        set(&mut args, field, self.folder.clone());
                    }
                    if !self.inside(args.get_text(field).unwrap_or("")) {
                        return Err(out("path"));
                    }
                }
                if call.scope == Rule::FileChanges {
                    if let Some(patch) = args.get_text("changes") {
                        let changes =
                            layerfs_store_service::filesystem::change::patch::changes(patch)?;
                        args = with_field(args, "changes", changes);
                        args = with_field(args, UNIFIED_PATCH, SdkValue::Bool(true));
                    }
                    let changes = match &mut args {
                        SdkValue::Map(fields) => fields.iter_mut().find(|(n, _)| n == "changes"),
                        _ => None,
                    };
                    let Some((_, SdkValue::List(changes))) = changes else {
                        return Err(out("path"));
                    };
                    for change in changes {
                        // a `cp` change's `from` is the Branch or Commit it
                        // copies from, as `file.cp`'s is; a `mv`'s is a path
                        let copy = change.get_text("op") == Some("cp");
                        for field in ["path", "from", "to"] {
                            let Some(given) = change.get_text(field) else {
                                continue;
                            };
                            if copy && field == "from" {
                                let composed = self.reference(given)?;
                                set(change, field, composed);
                            } else if !self.inside(given) {
                                return Err(out("path"));
                            }
                        }
                    }
                }
                if self.folder != "/" {
                    set(&mut args, FILE_PARENT_FLOOR, self.folder.clone());
                }
                // `at` and `expected` name Commits and are never composed;
                // `file.cp`'s `from` names a Branch or Commit, `file.mv`'s a path
                for field in ["branch", "from"] {
                    let reference =
                        field == "branch" || call.arg(field).is_some_and(|arg| arg.commit_id);
                    if let Some(given) = args
                        .get_text(field)
                        .filter(|_| reference)
                        .map(str::to_owned)
                    {
                        set(&mut args, field, self.reference(&given)?);
                    }
                }
            }
            Rule::BranchList => {
                bound(&args)?;
                self.compose("main")?;
                let namespace = self.branch.clone().unwrap_or_default();
                set(&mut args, NAMESPACE, namespace);
            }
            Rule::BranchFork => {
                bound(&args)?;
                // `from` is the namespace's `main` when left off; `at` names
                // a Commit and is never composed
                let from = args.get_text("from").unwrap_or("main").to_owned();
                set(&mut args, "from", self.reference(&from)?);
                let given = args.get_text("name").unwrap_or("").to_owned();
                set(&mut args, "name", self.compose(&given)?);
            }
            Rule::BranchMerge => {
                bound(&args)?;
                for field in ["branch", "from"] {
                    let given = args.get_text(field).unwrap_or("").to_owned();
                    set(&mut args, field, self.compose(&given)?);
                }
                if let Some(given) = args.get_text("into").map(str::to_owned) {
                    set(&mut args, "into", self.compose(&given)?);
                }
            }
            Rule::BranchGet | Rule::BranchPublish => {
                // `at` and `expected` name Commits and are never composed
                bound(&args)?;
                let given = args.get_text("branch").unwrap_or("").to_owned();
                set(&mut args, "branch", self.compose(&given)?);
            }
            Rule::WorkspaceMount => {
                if args.get_text("project") != Some(self.project.as_str()) {
                    return Err(out("project"));
                }
                if args.get_text("branch").is_some_and(|b| b != "main") {
                    return Err(out("branch"));
                }
                // it would end the Store's daemon with every Workspace it
                // serves, those outside the scope too
                if args.get_bool("force") {
                    return Err(out("force"));
                }
                set(&mut args, "branch", self.compose("main")?);
            }
            Rule::WorkspaceExec => {
                // the command starts in the scope's folder, or a `cwd` inside it
                if args.get("cwd").is_none_or(|value| *value == SdkValue::Null) {
                    set(&mut args, "cwd", self.folder.clone());
                }
                if !self.inside(args.get_text("cwd").unwrap_or("")) {
                    return Err(out("path"));
                }
                args = self.bind(args);
            }
            Rule::Workspace => args = self.bind(args),
        }
        Ok(args)
    }

    /// What `call` answered, under this scope: a Branch read by its scoped
    /// name is answered by that name, relative to the namespace.
    pub fn answer(&self, call: &Call, value: SdkValue) -> SdkValue {
        if call.scope != Rule::BranchGet {
            return value;
        }
        let prefix = format!("{}.", self.branch.as_deref().unwrap_or(""));
        match value
            .get_text("branch")
            .and_then(|n| n.strip_prefix(&prefix))
            .map(str::to_owned)
        {
            Some(name) => with_field(value, "branch", SdkValue::Text(name)),
            None => value,
        }
    }

    /// A `workspace` call's Workspace must be one of the scope's project
    /// (records layout 4, D4) and, when the scope has a Branch namespace, on
    /// a Branch `<namespace>.<name>`: its record in the home names both.
    /// A Workspace with no record here, in a Sandbox on a machine other
    /// than the host, is its machine's worker's: admitted when the Sandbox
    /// runs a daemon of the scope's Store, and the worker checks its record
    /// against the call's [`IN_PROJECT`] and [`NAMESPACE`] before any
    /// effect. A mount names its project itself ([`Rule::WorkspaceMount`]).
    /// Checked in `home` before dispatch; other calls pass.
    pub fn owns(&self, home: &Path, call: &Call, args: &SdkValue) -> Result<(), SdkRefusal> {
        let (sandbox, workspace) = match call.scope {
            // a host mount (`--host`) is in the built-in host environment
            Rule::WorkspaceMount if args.get_bool("host") => {
                (layerfs_home::names::HOST_ENVIRONMENT, None)
            }
            Rule::WorkspaceMount => (args.get_text("sandbox").unwrap_or(""), None),
            Rule::WorkspaceExec | Rule::Workspace => args
                .get_text("workspace")
                .and_then(|ws| ws.split_once(':'))
                .map_or(("", None), |(sandbox, name)| (sandbox, Some(name))),
            _ => return Ok(()),
        };
        if layerfs_home::names::name("sandbox", sandbox).is_err() {
            return Err(out("sandbox"));
        }
        let Some(workspace) = workspace else {
            return Ok(());
        };
        let Some(record) = layerfs_sandbox::status::inventory::sandbox(home, sandbox)? else {
            return Err(out("sandbox"));
        };
        let folder = record.dir(home);
        let subject = if call.family == "workspace" && call.call == "unmount" {
            layerfs_sandbox::record::unmount_guard::subject(&folder, workspace)?
        } else {
            layerfs_sandbox::record::discovery::workspace_at(&folder, workspace)?
        };
        match subject {
            Some(found) if self.workspaces().holds(&found) => Ok(()),
            Some(_) => Err(out("workspace")),
            // the host machine's Workspace records are this home's
            None if record.machine() == layerfs_home::names::HOST_MACHINE => Err(out("workspace")),
            None => {
                let store = self.project.split_once('/').map_or("", |(store, _)| store);
                match record.daemon_of(store) {
                    Some(_) => Ok(()),
                    None => Err(out("workspace")),
                }
            }
        }
    }
}
