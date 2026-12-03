//! Inspect kind `workspaces` `{ sandbox }` (layerfs-project#227 §1.3),
//! both sides: the caller's ask ([`ask`]) and the worker's read of one
//! Sandbox's Workspace records ([`serve`], [`read`]), under the inspect
//! admission, with no lock, no Store and no daemon call.
//!
//! The Workspace records of a Sandbox on a worker machine (docker, Lima,
//! Apple Container, forwarded) live under that worker's root; the home
//! holds them only for `native` and a Sandbox it reaches directly, where
//! [`read`] runs on the home itself. A record that cannot be read is left
//! out, as `home get --with tree` left it out (its Store, and so its
//! daemon, is not known). A worker that answers `Busy` or `Unavailable`
//! leaves the daemons' Workspaces not listed, never an error.
use crate::Side;
use layerfs_home::disk::paths;
use layerfs_home::names::SandboxName;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::WorkspaceRecord;
use layerfs_sandbox::route::inspect::Budget;
use std::path::Path;

/// The inspect kind's word.
pub const KIND: &str = "workspaces";

/// One Workspace as its record names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Listed {
    /// The name its mount gave it (an older record's path).
    pub name: String,
    /// The Store whose daemon serves it.
    pub store: Option<String>,
    /// Its project, `<store>/<project>`.
    pub project: Option<String>,
    /// The Branch it has mounted.
    pub branch: Option<String>,
}

impl Listed {
    fn of(record: &WorkspaceRecord) -> Option<Self> {
        Some(Listed {
            name: record.name().or(record.path())?.to_owned(),
            store: record.store().map(str::to_owned),
            project: record.qualified(),
            branch: record.branch().map(str::to_owned),
        })
    }

    fn to_sdk(&self) -> SdkValue {
        SdkValue::map([
            ("name", SdkValue::text(&self.name)),
            ("store", SdkValue::opt_text(self.store.clone())),
            ("project", SdkValue::opt_text(self.project.clone())),
            ("branch", SdkValue::opt_text(self.branch.clone())),
        ])
    }

    fn from_sdk(row: &SdkValue) -> Option<Self> {
        let text = |key: &str| row.get_text(key).map(str::to_owned);
        Some(Listed {
            name: text("name")?,
            store: text("store"),
            project: text("project"),
            branch: text("branch"),
        })
    }
}

/// Sandbox `sandbox`'s Workspace records under `root` (a home, or a
/// worker's root), ordered by name, and whether every record was read:
/// between records `spent` is asked, and once it says the time is spent
/// the read stops with what it has (`false`). A Sandbox with no Workspace
/// folder has none; a record that cannot be read is left out.
pub fn read(
    root: &Path,
    sandbox: &str,
    spent: &dyn Fn() -> bool,
) -> Result<(Vec<Listed>, bool), SdkRefusal> {
    let entries = match std::fs::read_dir(paths::workspace_dir(root, sandbox)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), true))
        }
        Err(error) => return Err(failed(error)),
    };
    let mut found = Vec::new();
    for entry in entries {
        if spent() {
            found.sort();
            return Ok((found, false));
        }
        let path = entry.map_err(failed)?.path();
        let file = path.file_name().and_then(|n| n.to_str()).unwrap_or(".");
        if file.starts_with('.') || !file.ends_with(".json") {
            continue;
        }
        if let Some(listed) =
            (WorkspaceRecord::read(&path).ok().flatten()).and_then(|r| Listed::of(&r))
        {
            found.push(listed);
        }
    }
    found.sort();
    Ok((found, true))
}

/// The admitted request `{ kind: workspaces, sandbox }` on `side`:
/// `{ sandbox, workspaces: [{ name, store, project, branch }], complete }`,
/// read from files under that side's root.
pub fn serve(side: &Side<'_>, request: &SdkValue, budget: &Budget) -> Outcome {
    let name = request
        .get_text("sandbox")
        .ok_or_else(|| refused("InvalidInput", "inspect `workspaces` names its sandbox"))?;
    let name = SandboxName::parse(name)?;
    let (Side::Home(root) | Side::Worker(root)) = side;
    let (found, complete) = read(root, name.as_str(), &|| budget.spent())?;
    Ok(SdkValue::map([
        ("sandbox", SdkValue::text(name.as_str())),
        (
            "workspaces",
            SdkValue::List(found.iter().map(Listed::to_sdk).collect()),
        ),
        ("complete", SdkValue::Bool(complete)),
    ]))
}

/// Sandbox `sandbox`'s Workspace records as machine `machine`'s worker
/// holds them: one inspect `workspaces` request, its refusal (`Busy`,
/// `Unavailable`, or an older worker's `InvalidInput`) as it came. An
/// answer cut by the worker's time is `Unavailable`: part of a list is not
/// the list.
pub fn ask(home: &Path, machine: &str, sandbox: &str) -> Result<Vec<Listed>, SdkRefusal> {
    let args = SdkValue::map([("sandbox", SdkValue::text(sandbox))]);
    let answer = crate::ask(home, machine, KIND, args)?;
    if answer.get("complete") != Some(&SdkValue::Bool(true)) {
        return Err(refused(
            "Unavailable",
            format!("the worker of machine {machine} read part of Sandbox {sandbox}'s Workspace records before its time ran out"),
        ));
    }
    let rows = match answer.get("workspaces") {
        Some(SdkValue::List(rows)) => rows,
        _ => {
            return Err(refused(
                "Failed",
                format!("the worker of machine {machine} answered no Workspace list"),
            ))
        }
    };
    let mut found: Vec<Listed> = rows.iter().filter_map(Listed::from_sdk).collect();
    found.sort();
    Ok(found)
}
