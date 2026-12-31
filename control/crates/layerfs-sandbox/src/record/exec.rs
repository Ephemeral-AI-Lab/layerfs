//! A running command's record (compute-plane 2.0 §5.2, D-10):
//! `<sandbox folder>/workspace/<workspace id>/exec/<exec id>.json`, beside
//! the Workspace's own record `workspace/<workspace id>.json`, on the side
//! that keeps that record (the home on `native`, a worker's root elsewhere).
//!
//! `{ v, id, workspace, path, name, owner, route, stop, started, tag?,
//! program?, caller?, cancel?, detached? }`: its owner process (pid, kernel start time,
//! boot, as an `op` names its owner), its route (`local`), its stop handle
//! (`{ cgroup: { path } }` or `{ group: { pgid, leader } }`, null until
//! known), the log tag of the call that started it and the program its
//! command starts with ([`program`]; each written only when there is one,
//! so never in a record from before layerfs-project#178). A cancel marks
//! it (`cancel`, when) before it signals. It is created new under the
//! Sandbox lock when the command starts (a duplicate id is refused without
//! a scan) and removed when the command ends, or kept with `detached: true`
//! while background descendants remain ([`Running`]). A non-detached record
//! whose owner is gone is stale: [`running`] leaves it out.
use crate::exec::id::ExecId;
use crate::record::lock_in;
use crate::Stop;
use layerfs_home::disk::{now_ms, read_record, write_entity};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Where a command runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// In this record's side's own kernel.
    Local,
}

/// One running command's record.
#[derive(Clone, Debug, PartialEq)]
pub struct ExecRecord {
    /// Its exec id.
    pub id: String,
    /// Its Workspace's id (64 hex digits).
    pub workspace: String,
    /// Its Workspace's kernel path.
    pub path: String,
    /// Its Workspace's name, if it has one.
    pub name: Option<String>,
    /// Its owner process's identity fields.
    pub owner: SdkValue,
    /// Where it runs.
    pub route: Route,
    /// Its stop handle, once known.
    pub stop: Option<Stop>,
    /// When it started (ms since the epoch).
    pub started: i64,
    /// When a cancel marked it, if one did.
    pub cancel: Option<i64>,
    /// The log tag of the call that started it, if it had one.
    pub tag: Option<String>,
    /// The program its command starts with ([`program`]).
    pub program: Option<String>,
    /// The caller of the `workspace.exec` call that started it, if it had
    /// one, stored whole.
    pub caller: Option<String>,
    /// True once the root process exited and `workspace.exec` answered while
    /// background descendants still ran in its stop handle.
    pub detached: bool,
}

/// The longest [`program`] a record keeps, in characters.
const PROGRAM_MAX: usize = 64;

/// The program bash `command` starts with, for its record and
/// `sandbox.get`'s `running`: its first word that is not a variable
/// assignment (`NAME=value`), cut to [`PROGRAM_MAX`] characters. Words
/// are split as bash splits them, so a quoted value with spaces stays one
/// word: no argument and no environment value is ever kept.
pub fn program(command: &str) -> Option<String> {
    let mut words = vec![String::new()];
    let (mut quote, mut escaped) = (None, false);
    for c in command.chars() {
        match (quote, c) {
            _ if escaped => escaped = false,
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(c),
            (None, c) if c.is_whitespace() => {
                words.push(String::new());
                continue;
            }
            _ => {}
        }
        words.last_mut()?.push(c);
    }
    let assigned = |word: &str| {
        word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let first = (words.iter()).find(|word| !word.is_empty() && !assigned(word))?;
    let kept = first.chars().filter(|c| !c.is_control());
    Some(kept.take(PROGRAM_MAX).collect())
}

/// The folder of Workspace `workspace`'s records in Sandbox folder `dir`.
pub fn workspace_dir(dir: &Path, workspace: &str) -> PathBuf {
    dir.join("workspace").join(workspace)
}

/// The record of command `id` of Workspace `workspace` in Sandbox folder `dir`.
pub fn file(dir: &Path, workspace: &str, id: &str) -> PathBuf {
    workspace_dir(dir, workspace)
        .join("exec")
        .join(format!("{id}.json"))
}

impl ExecRecord {
    /// A record of command `id`, owned by this process, started now.
    pub fn new(id: &ExecId, workspace: &str, (path, name): (&str, Option<&str>)) -> Self {
        Self {
            id: id.to_string(),
            workspace: workspace.to_owned(),
            path: path.to_owned(),
            name: name.map(str::to_owned),
            owner: Self::new_owner(),
            route: Route::Local,
            stop: None,
            started: now_ms(),
            cancel: None,
            tag: None,
            program: None,
            caller: None,
            detached: false,
        }
    }

    /// The record of a command `command` that the call tagged `tag`
    /// started: its tag when a log line may carry it
    /// (`layerfs_home::log::calls::tag`), its [`program`] and the call's
    /// caller, stored whole when there is one.
    pub fn started_by(mut self, tag: Option<&str>, caller: Option<&str>, command: &str) -> Self {
        self.tag = tag.and_then(layerfs_home::log::calls::tag);
        self.program = program(command);
        self.caller = caller.map(str::to_owned);
        self
    }

    /// The command as `sandbox.get` lists it under its Workspace's
    /// `running`: `{ exec_id, started, tag, program, caller }`, nothing
    /// more.
    pub fn shown(&self) -> SdkValue {
        SdkValue::map([
            ("exec_id", SdkValue::text(&self.id)),
            ("started", SdkValue::Int(self.started)),
            ("tag", SdkValue::opt_text(self.tag.clone())),
            ("program", SdkValue::opt_text(self.program.clone())),
            ("caller", SdkValue::opt_text(self.caller.clone())),
        ])
    }

    /// This process's identity fields, as a record names its owner.
    pub fn new_owner() -> SdkValue {
        SdkValue::Map(
            (layerfs_home::record::process::identity().into_iter())
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        )
    }

    /// Whether its owner process is the one it names and still runs.
    pub fn owned(&self) -> bool {
        layerfs_home::record::process::recorded_alive(&self.owner)
    }

    /// Whether this record names a command that is still active: either a
    /// foreground exec whose owner still runs, or a `detached` exec whose
    /// stop handle still has running descendants.
    pub fn active(&self) -> bool {
        if !self.detached {
            return self.owned();
        }
        self.stop
            .as_ref()
            .is_some_and(|handle| crate::runtime::stop::running(handle).unwrap_or(true))
    }

    /// The record as written.
    pub fn encode(&self) -> SdkValue {
        let text = |text: &str| SdkValue::text(text);
        let route = "local".to_owned();
        let mut fields = vec![
            ("id", text(&self.id)),
            ("workspace", text(&self.workspace)),
            ("path", text(&self.path)),
            ("name", SdkValue::opt_text(self.name.clone())),
            ("owner", self.owner.clone()),
            ("route", SdkValue::Text(route)),
            (
                "stop",
                self.stop.as_ref().map_or(SdkValue::Null, stop_value),
            ),
            ("started", SdkValue::Int(self.started)),
        ];
        // written only when there is one, so a record from before the
        // fields is put back byte for byte by a cancel that rewrites it
        fields.extend(self.tag.as_deref().map(|tag| ("tag", text(tag))));
        fields.extend(self.program.as_deref().map(|p| ("program", text(p))));
        fields.extend(
            self.caller
                .as_deref()
                .map(|caller| ("caller", text(caller))),
        );
        fields.extend(self.cancel.map(|at| ("cancel", SdkValue::Int(at))));
        if self.detached {
            fields.push(("detached", SdkValue::Bool(true)));
        }
        SdkValue::Map(fields.into_iter().map(|(n, v)| (n.to_owned(), v)).collect())
    }

    /// The record `value` holds; `None` when it is not one.
    pub fn decode(value: &SdkValue) -> Option<Self> {
        let text = |name: &str| value.get_text(name).map(str::to_owned);
        let route = match value.get_text("route")? {
            "local" => Route::Local,
            _ => return None,
        };
        Some(Self {
            id: text("id")?,
            workspace: text("workspace")?,
            path: text("path")?,
            name: text("name"),
            owner: value.get("owner")?.clone(),
            route,
            stop: value.get("stop").and_then(stop_of),
            started: value.get_int("started")?,
            cancel: value.get_int("cancel"),
            tag: text("tag"),
            program: text("program"),
            caller: text("caller"),
            detached: value.get_bool("detached"),
        })
    }
}

/// Encodes a stop handle for a record.
pub fn stop_value(stop: &Stop) -> SdkValue {
    match stop {
        Stop::Cgroup { path } => SdkValue::map([(
            "cgroup",
            SdkValue::map([("path", SdkValue::text(path.display().to_string()))]),
        )]),
        Stop::Group { pgid, leader } => SdkValue::map([(
            "group",
            SdkValue::map([
                ("pgid", SdkValue::Int(i64::from(*pgid))),
                ("pid", SdkValue::Int(i64::from(leader.pid))),
                ("pid_start", SdkValue::text(leader.start.to_string())),
                (
                    "pid_boot",
                    SdkValue::opt_text(leader.boot.map(|boot| format!("{boot:032x}"))),
                ),
            ]),
        )]),
    }
}

/// The stop handle [`stop_value`] wrote, if `value` is one.
pub fn stop_of(value: &SdkValue) -> Option<Stop> {
    if let Some(cgroup) = value.get("cgroup") {
        return Some(Stop::Cgroup {
            path: PathBuf::from(cgroup.get_text("path")?),
        });
    }
    let group = value.get("group")?;
    let int = |name: &str| group.get_int(name).and_then(|n| u32::try_from(n).ok());
    Some(Stop::Group {
        pgid: int("pgid")?,
        leader: LocalProcess {
            pid: int("pid")?,
            start: group.get_text("pid_start")?.parse().ok()?,
            boot: (group.get_text("pid_boot")).and_then(|b| u128::from_str_radix(b, 16).ok()),
        },
    })
}

/// The record at `path`, if there is one; one that is not a record is
/// refused, never taken for an ended command.
pub fn read(path: &Path) -> Result<Option<ExecRecord>> {
    match read_record(path)? {
        None => Ok(None),
        Some(value) => ExecRecord::decode(&value).map(Some).ok_or_else(|| {
            refused(
                "Failed",
                format!("{} is not an exec record", path.display()),
            )
        }),
    }
}

/// Every command record in Sandbox folder `dir`, of Workspace `workspace`
/// or of all its Workspaces, each with its file. One removed while they
/// are listed is left out.
pub fn listed(dir: &Path, workspace: Option<&str>) -> Result<Vec<(PathBuf, ExecRecord)>> {
    let workspaces = match workspace {
        Some(workspace) => vec![workspace_dir(dir, workspace)],
        None => folders(&dir.join("workspace"))?,
    };
    let mut found = Vec::new();
    for folder in workspaces {
        for path in entries(&folder.join("exec"))? {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(".");
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            found.extend(read(&path)?.map(|record| (path, record)));
        }
    }
    Ok(found)
}

/// The commands still running in Sandbox folder `dir`, of Workspace
/// `workspace` (only records in its folder that name it) or of all its
/// Workspaces ([`listed`]), oldest first: every
/// record active by [`ExecRecord::active`] (its owner process runs, or a
/// `detached` record with live descendants), the rule
/// `sandbox.remove` and `workspace.unmount` refuse `Busy` by
/// ([`super::cancel::settle`]). An ended stale/detached record is left out and
/// left alone: this is a read, and the next cancel, settle, unmount or close
/// ends/reaps it. `None` when the records cannot be read.
pub fn running(dir: &Path, workspace: Option<&str>) -> Option<Vec<ExecRecord>> {
    let mut live: Vec<ExecRecord> = (listed(dir, workspace).ok()?.into_iter())
        .map(|(_, record)| record)
        .filter(|record| workspace.is_none_or(|id| record.workspace == id))
        .filter(ExecRecord::active)
        .collect();
    live.sort_by(|a, b| (a.started, &a.id).cmp(&(b.started, &b.id)));
    Some(live)
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(failed(error)),
        Ok(items) => (items.map(|item| item.map(|item| item.path())))
            .collect::<std::io::Result<_>>()
            .map_err(failed),
    }
}

fn folders(dir: &Path) -> Result<Vec<PathBuf>> {
    Ok(entries(dir)?.into_iter().filter(|p| p.is_dir()).collect())
}

/// Removes `path`, then its `exec/` folder when it holds nothing more. Its
/// Workspace's folder stays until the unmount, which may be marking it closed.
pub fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    if let Some(exec) = path.parent() {
        let _ = fs::remove_dir(exec);
    }
    Ok(())
}

/// The record of one command this process runs, held while it runs: made
/// new under Sandbox `sandbox`'s lock in its folder `dir` ([`Running::start`]),
/// told the command's stop handle at spawn ([`Running::spawned`]), and
/// completed by [`Running::finish`] (kept marked `detached` when lingering
/// descendants may remain, otherwise removed) or removed on drop on failure.
pub struct Running {
    dir: PathBuf,
    sandbox: String,
    path: PathBuf,
    ended: bool,
}

/// The file that marks Workspace `workspace` closing: no command registers
/// once it is there.
pub fn closed_marker(dir: &Path, workspace: &str) -> PathBuf {
    workspace_dir(dir, workspace).join("closed")
}

/// Marks Workspace `workspace` closing, before its commands are stopped. It
/// needs no lock.
pub(crate) fn mark_closed(dir: &Path, workspace: &str) -> Result<()> {
    layerfs_home::disk::private_dir(&workspace_dir(dir, workspace))?;
    fs::File::create(closed_marker(dir, workspace)).map_err(failed)?;
    Ok(())
}

/// Whether Workspace `workspace` is marked closing.
pub fn is_closed(dir: &Path, workspace: &str) -> Result<bool> {
    closed_marker(dir, workspace).try_exists().map_err(failed)
}

impl Running {
    /// Records `record` new. A live record of the same id is the same
    /// command id running: refused `Exists`. A stale one (its owner gone)
    /// is ended first and replaced ([`super::cancel::stale`]).
    pub fn start(dir: &Path, sandbox: &str, record: &ExecRecord) -> Result<Self> {
        Self::start_checked(dir, sandbox, record, || Ok(()))
    }

    /// [`Self::start`] of a Workspace not marked closing that `admit` lets
    /// in, both checked under the lock the record is written under.
    pub fn start_checked(
        dir: &Path,
        sandbox: &str,
        record: &ExecRecord,
        admit: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        let path = file(dir, &record.workspace, &record.id);
        let exists = |why: &str| {
            refused(
                "Exists",
                format!(
                    "Workspace {sandbox}:{} {why} exec_id {}: pick another exec_id, or cancel \
                     it with workspace.cancel",
                    record.name.as_deref().unwrap_or(&record.path),
                    record.id
                ),
            )
        };
        let lock = lock_in(dir, sandbox)?;
        // a Workspace that is gone says so first
        admit()?;
        if is_closed(dir, &record.workspace)? {
            let name = record.name.as_deref().unwrap_or(&record.workspace);
            return Err(refused(
                "NotMounted",
                format!(
                    "Workspace {sandbox}:{name} is being closed, or a close of it failed: no \
                     command starts in it. Commit what it still holds, then unmount it with \
                     `layerfs workspace unmount {sandbox}:{name}`"
                ),
            ));
        }
        if let Some(found) = read(&path)? {
            if found.active() {
                return Err(exists("already runs a command with"));
            }
            crate::exec::settle::reap_inactive(dir, &path, &found)?;
        }
        let mut record = record.clone();
        record.cancel = crate::exec::pending::consume(&path)?.or(record.cancel);
        // A removal of the Sandbox takes no lock either, and the mark goes with
        // the folder. One made anew has another lock: nothing starts in it.
        let stands = || match lock.is_current(&dir.join("lock"))? {
            true => Ok(()),
            false => Err(refused(
                "NoSuchSandbox",
                format!("Sandbox {sandbox} was removed as the command started"),
            )),
        };
        stands()?;
        write_entity(&path, &record.encode())?;
        let written = stands();
        drop(lock);
        let running = Self {
            dir: dir.to_owned(),
            sandbox: sandbox.to_owned(),
            path,
            ended: false,
        };
        written.map(|()| running)
    }

    /// Records the command's stop handle once it is known and before the
    /// command runs: a record without one, whose owner is gone, is of a
    /// command that never ran. A cancel before that finds no handle and is
    /// answered as one this owner carries out. Such a cancel, marked
    /// first, is refused here as interrupted: the runtime then ends the
    /// process that was to become the command.
    pub fn spawned(&self, stop: &Stop) -> std::io::Result<()> {
        let io = |refusal: SdkRefusal| std::io::Error::other(refusal.message);
        let lock = lock_in(&self.dir, &self.sandbox).map_err(io)?;
        let mut record = read(&self.path)
            .map_err(io)?
            .ok_or_else(|| std::io::Error::other("the command's record was removed"))?;
        let stands = || lock.is_current(&self.dir.join("lock")).unwrap_or(false);
        if record.cancel.is_none() && stands() {
            if record.stop.as_ref() != Some(stop) {
                record.stop = Some(stop.clone());
                write_entity(&self.path, &record.encode()).map_err(io)?;
            }
            // After the handle is written: a close takes no lock, so it reads
            // the handle or this finds its mark, or the Sandbox's folder gone.
            if !is_closed(&self.dir, &record.workspace).unwrap_or(true) && stands() {
                return Ok(());
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "the command was cancelled as it started",
        ))
    }

    /// Removes the record once the command ended: whether a cancel marked
    /// it.
    pub fn end(self) -> Result<bool> {
        self.finish(false)
    }

    /// Completes the record once the root command ended. When `keep_detached`
    /// is true and a stop handle is known, keeps the record marked `detached`
    /// (even if a cancel previously
    /// marked it, so an unconfirmed or raced cancel never drops custody of live
    /// descendants) so a later `workspace.cancel`, `workspace.unmount`, or
    /// `sandbox.remove` can still end lingering descendants; otherwise removes
    /// it. Returns whether a cancel marked it or its Workspace is closing: a
    /// record that is gone went with its Workspace, which ended the command.
    pub fn finish(mut self, keep_detached: bool) -> Result<bool> {
        self.ended = true;
        let _sandbox = lock_in(&self.dir, &self.sandbox)?;
        let Some(mut record) = read(&self.path)? else {
            return Ok(true);
        };
        let cancelled =
            record.cancel.is_some() || is_closed(&self.dir, &record.workspace).unwrap_or(false);
        if keep_detached && record.stop.is_some() {
            record.detached = true;
            write_entity(&self.path, &record.encode())?;
        } else {
            remove(&self.path)?;
        }
        Ok(cancelled)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.ended {
            if let Ok(_sandbox) = lock_in(&self.dir, &self.sandbox) {
                let _ = remove(&self.path);
            }
        }
    }
}
