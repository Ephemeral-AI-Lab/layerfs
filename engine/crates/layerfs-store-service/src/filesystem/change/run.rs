//! Atomic filesystem calls over a private, indexed Workspace. One capture and
//! canonical construction publishes the whole change list; validation failures
//! close only that private overlay. An uncertain Commit is answered `Unknown`
//! and leaves its Workspace to `StoreService::retain`.
use super::copy_at::Sources;
use super::mutation::{unpublished, Mutation};
use super::preview::Preview;
use crate::filesystem::{root, tree::visibility::Visibility};
use crate::lookup::{self as args, Answer, Arg};
use crate::service::NamedBindFailure;
use crate::store::{BindError, BindPhase};
use crate::StoreService;
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_history::{BranchRecord, CommitOutcome, CommitVia, LayerStackRecord, WorkspaceId};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

/// The changes of one call, pulled while they are applied, and the content
/// of each streamed write among them. Only one change and one piece are held
/// at a time, or what [`Ahead`](super::ahead::Ahead) takes together. The
/// source ends only after its whole input was received, so a call whose
/// input stops early is refused and commits nothing.
pub trait Source {
    /// The next changes, when the source has just taken several together,
    /// for the plan of their reads.
    fn ahead(&mut self) -> Vec<&SdkValue> {
        Vec::new()
    }
    /// The next change, in the engine's form; `None` after the last one.
    fn next(&mut self) -> Result<Option<SdkValue>, SdkRefusal>;
    /// The next piece of the streamed write last returned; `None` at its end.
    fn piece(&mut self) -> Result<Option<&[u8]>, SdkRefusal>;
}

/// The changes of a file call: listed in its arguments, or streamed.
pub enum Changes<'s, 'a> {
    /// Every change, read before the call.
    Listed(&'s [Arg<Change<'a>>]),
    /// Changes read from `parse`d records of a source as they are applied.
    Streamed {
        /// Where the records and pieces come from.
        source: &'s mut dyn Source,
        /// One record as its change.
        parse: for<'v> fn(&'v SdkValue) -> Arg<Change<'v>>,
    },
}

/// One change of a file call, with checked absolute paths.
pub enum Change<'a> {
    /// Replace the file's bytes, creating it with `mode` (default 0o644).
    /// An existing file keeps its mode unless `mode` is given.
    Write {
        path: String,
        bytes: &'a [u8],
        mode: Option<u32>,
    },
    /// [`Change::Write`] whose bytes follow the change in its source.
    Streamed { path: String, mode: Option<u32> },
    /// Replace the one occurrence of `old` with `new`, or with `all`
    /// every occurrence.
    Edit {
        path: String,
        old: &'a str,
        new: &'a str,
        all: bool,
    },
    /// Apply a unified diff section at its original line positions.
    Patch {
        path: String,
        action: super::patch::Action,
        body: &'a str,
        mode: Option<u32>,
    },
    /// Create the directory and its missing parents. A created `path` gets
    /// `mode` (default 0o755); missing parents get 0o755, and an existing
    /// directory keeps its mode, as `mkdir -p -m` does.
    Mkdir { path: String, mode: Option<u32> },
    /// Set the entry's permission bits.
    Chmod { path: String, mode: u32 },
    /// Remove the entry; a folder that is not empty only when `recursive`.
    Rm { path: String, recursive: bool },
    /// Copy the entry, recursively: as the call's Workspace holds it, or
    /// with `at` (a Branch name, `main`, or a Commit id or prefix) as that
    /// one Commit holds it. An existing `to` is refused `Exists` unless
    /// `overwrite`, which replaces it.
    Cp {
        from: String,
        to: String,
        at: Option<&'a str>,
        overwrite: bool,
    },
    /// Rename the entry.
    Mv { from: String, to: String },
}

pub struct WriteOptions<'a> {
    pub attempt: Option<layerfs_history::CommitAttempt>,
    pub message: Option<&'a str>,
    pub caller: Option<&'a str>,
    pub expected: Option<&'a str>,
    /// A write refuses `Conflict` when its path exists at the head.
    pub create: bool,
    /// A Commit id or prefix in the Branch's history: the call refuses
    /// `Conflict` when a path it changes differs at the head from it.
    pub unchanged_since: Option<&'a str>,
    pub show_changes: bool,
    pub parent_floor: Option<&'a str>,
    pub create_parents: bool,
}

type Bound<'a> = (
    &'a str,
    Arc<crate::store::BoundWorkspace>,
    Option<super::guard::Since>,
);

/// Applies `changes` in order to a private Workspace on Branch `branch` of
/// `project` and commits them once, with `message` or the default one. A
/// change the caller refused is refused at its index, after the changes
/// before it. With `expected` (a Commit id or prefix), the head the
/// private Workspace bound to must be that Commit, else the call is
/// refused `HeadMoved` naming the head, before any change; a head that
/// moves after the bind merges as without it. `create` and
/// `unchanged_since` guard single paths against the same bound head
/// ([`guard`](super::guard)).
pub fn commit(
    service: &StoreService,
    project: &str,
    branch: Arg<&str>,
    changes: Changes<'_, '_>,
    options: WriteOptions<'_>,
) -> Answer {
    let (branch_name, workspace, since) =
        bind(service, project, branch, &options).map_err(unpublished)?;
    // No Commit can be in flight while the stream is being consumed.
    // Release the private namespace on refusal or unwind, then disarm the
    // guard before entering the uncertain-Commit custody path.
    struct Pending<'a>(&'a StoreService, Option<&'a crate::store::BoundWorkspace>);
    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            if let Some(workspace) = self.1.take() {
                close(self.0, workspace);
            }
        }
    }
    let mut pending = Pending(service, Some(&workspace));
    let (replaced, preview) = crate::telemetry::timed("files.change", |_| {
        let call = Call {
            project,
            branch: branch_name,
            since: since.as_ref(),
        };
        change(&workspace, changes, &options, call)
    })
    .map_err(unpublished)?;
    pending.1 = None;
    drop(pending);
    let outcome = workspace.commit_captured_identified(
        &crate::store::CommitOptions {
            force: false,
            message: Some(
                options
                    .message
                    .unwrap_or("Apply filesystem changes")
                    .to_owned(),
            ),
            caller: options.caller.map(str::to_owned),
            expected: None,
            writeback: false,
        },
        CommitVia::Files,
        options.attempt,
    );
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(failure) => {
            // Nothing was published, so no outcome depends on the Workspace,
            // even when its overlay broke and still holds the capture.
            if failure.unpublished() {
                let code = match &failure.error {
                    crate::store::CommitError::History(
                        layerfs_history::HistoryError::HeadMoved(_),
                    ) => "HeadMoved",
                    error if error.is_busy() => "Busy",
                    // Spec 5: the project epoch moved (a removal raced this
                    // write) or is gone after compaction; the Commit is
                    // refused with the spec's `Conflict`, nothing written.
                    crate::store::CommitError::History(
                        layerfs_history::HistoryError::Conflict(_),
                    ) => "Conflict",
                    crate::store::CommitError::History(
                        layerfs_history::HistoryError::Capacity(_),
                    ) => "Capacity",
                    crate::store::CommitError::Storage(error)
                    | crate::store::CommitError::Construction { storage: error, .. }
                        if error.is_capacity_refusal() =>
                    {
                        "Capacity"
                    }
                    _ => "Failed",
                };
                let mut refusal = match &failure.error {
                    crate::store::CommitError::Storage(error) => args::spill_refusal(error),
                    _ => None,
                }
                .unwrap_or_else(|| args::refuse(code, failure.to_string(), SdkValue::Null));
                let settled = failure.locally_settled
                    && failure.local_error.is_none()
                    && (failure.namespace.as_ref()).is_none_or(|held| !held.retained());
                if !settled {
                    refusal.message = format!(
                        "the call failed in its Commit. Nothing was committed; retrying the call is safe ({})",
                        refusal.message
                    );
                }
                close(service, &workspace);
                return Err(refusal);
            }
            return Err(service.retain(workspace, failure));
        }
    };
    close(service, &workspace);
    // The Branch moved since the private binding and changed a path this call
    // changed too: nothing was published, as for a Workspace Commit.
    let Some(history) = outcome.history else {
        let merge = outcome.merge.as_ref();
        let paths = merge.map_or_else(Vec::new, |m| {
            m.conflicts
                .iter()
                .map(|c| SdkValue::text(c.path.clone()))
                .collect()
        });
        return Err(args::refuse(
            "Conflict",
            format!(
                "the head moved and {} path(s) conflict with this call; nothing was committed",
                paths.len()
            ),
            SdkValue::map([
                ("branch", SdkValue::text(branch_name)),
                (
                    "head",
                    SdkValue::opt_text(
                        merge
                            .and_then(|m| m.head)
                            .map(|id| args::hex(id.as_slice())),
                    ),
                ),
                ("conflicts", SdkValue::List(paths)),
            ]),
        ));
    };
    let committed = matches!(&history, CommitOutcome::Committed { .. });
    // the Layer the Branch stands on, read only when an unchanged Branch has
    // no head Commit: then it is the head `branch get` names (#1628)
    let base = match &history {
        CommitOutcome::UpToDate { head: None, .. } => Some(
            workspace
                .snapshot()
                .map_err(crate::filesystem::change::mutation::read_failure)?
                .branch
                .base_layer,
        ),
        _ => None,
    };
    let mut answer = match history {
        CommitOutcome::Committed { record, .. } => SdkValue::map([
            ("kind", SdkValue::text("Committed")),
            ("branch", SdkValue::text(branch_name)),
            ("head", SdkValue::text(args::hex(record.id.as_slice()))),
            ("commit", args::commit_value(&record, Some(branch_name))),
            ("replaced", SdkValue::Int(replaced as i64)),
        ]),
        CommitOutcome::UpToDate { head, root } => SdkValue::map([
            ("kind", SdkValue::text("UpToDate")),
            ("branch", SdkValue::text(branch_name)),
            (
                "head",
                SdkValue::opt_text(head.map(|id| args::hex(id.as_slice()))),
            ),
            (
                "baseLayer",
                SdkValue::opt_text(base.map(|id| args::hex(id.as_slice()))),
            ),
            ("root", SdkValue::text(args::hex(root.as_bytes()))),
            ("replaced", SdkValue::Int(replaced as i64)),
        ]),
    };
    if let (Some(preview), SdkValue::Map(fields)) = (preview, &mut answer) {
        if committed {
            preview.into_fields(fields);
        } else {
            Preview::default().into_fields(fields);
        }
    }
    Ok(answer)
}

/// The project and Branch by name on the control reader, with the call's
/// refusals in their order: `NoSuchProject`, a refused `branch` argument,
/// `ReadOnly` for `main`, `NoSuchBranch`.
fn resolve<'a>(
    store: &Arc<crate::store::Store>,
    project: &str,
    branch: Arg<&'a str>,
) -> Result<(&'a str, BranchRecord, LayerStackRecord), SdkRefusal> {
    let stack = args::project(store, project)?;
    let branch_name = branch?;
    if branch_name == crate::history::MAIN {
        return Err(args::refuse(
            "ReadOnly",
            "main changes only through publish",
            SdkValue::Null,
        ));
    }
    let branch = args::branch(store, &stack, branch_name)?;
    Ok((branch_name, branch, stack))
}

/// The Branch's name, the call's private Workspace on it, and the Commit
/// `unchanged_since` resolved to. A refusal leaves no Workspace open.
fn bind<'a>(
    service: &StoreService,
    project: &str,
    branch: Arg<&'a str>,
    options: &WriteOptions<'_>,
) -> Result<Bound<'a>, SdkRefusal> {
    let store = &service.store;
    match (branch, options.expected) {
        // #818 W2: the bind finds the project and Branch by name with its
        // snapshot, in one read.
        (Ok(name), None) if name != crate::history::MAIN && options.unchanged_since.is_none() => {
            Ok((name, bind_named(service, project, name)?, None))
        }
        (branch, expected) => {
            let (branch_name, branch, stack) =
                crate::telemetry::timed("files.resolve", |_| resolve(store, project, branch))?;
            let id = workspace_id()?;
            store.prepare_history_write().map_err(args::history)?;
            let workspace = crate::telemetry::timed("files.bind", |timing| {
                service.bind(id, branch.id, timing)
            })?;
            let mut since = None;
            if expected.is_some() || options.unchanged_since.is_some() {
                let bound = workspace
                    .snapshot()
                    .map_err(crate::filesystem::change::mutation::failure);
                let guard = bound.and_then(|base| {
                    let head = crate::history::whiteout::node_of(&base);
                    let what = format!("Branch {branch_name}");
                    crate::history::resolve::expect(store, &stack, expected, &what, head)?;
                    let given = options.unchanged_since;
                    let resolve =
                        |text| super::guard::since(store, &stack, branch_name, text, head);
                    since = given.map(resolve).transpose()?;
                    Ok(())
                });
                if let Err(refusal) = guard {
                    close(service, &workspace);
                    return Err(refusal);
                }
            }
            Ok((branch_name, workspace, since))
        }
    }
}

/// A fresh identity for the call's private Workspace.
fn workspace_id() -> Result<WorkspaceId, SdkRefusal> {
    let key = layerfs_protocol::duplex::generate_keypair().map_err(args::failed)?;
    WorkspaceId::from_authority(key.public).map_err(args::history)
}

/// The private Workspace on Branch `branch` of `project`, bound by name
/// (#818 W2) with the refusals [`resolve`] gives, in its order: a refusal
/// the call meets before the bind reads the project and Branch (no
/// Workspace key, SQLite's deferred writer refused, the overlay owner's
/// start failed, call capacity full, a reader that did not open) comes after
/// the lookups, as before, and is `Failed` (the writer's own refusal for the
/// writer) when they pass.
fn bind_named(
    service: &StoreService,
    project: &str,
    branch: &str,
) -> Result<Arc<crate::store::BoundWorkspace>, SdkRefusal> {
    let lookups_first = |refusal: SdkRefusal| {
        let resolved = crate::telemetry::timed("files.resolve", |_| {
            resolve(&service.store, project, Ok(branch))
        });
        resolved.err().unwrap_or(refusal)
    };
    let id = workspace_id().map_err(lookups_first)?;
    // #819: SQLite's deferred writer opens before any write bind; its
    // refusal, like the others before the bind reads, follows the lookups.
    (service.store.prepare_history_write()).map_err(|error| lookups_first(args::history(error)))?;
    let bound = crate::telemetry::timed("files.bind", |timing| {
        service.bind_named(id, project, branch, timing)
    });
    bound.map_err(|failure| match failure {
        NamedBindFailure::Admission(message) => lookups_first(args::failed(message)),
        NamedBindFailure::Bind {
            refusal,
            looked_up: false,
        } => lookups_first(args::failed(refusal)),
        NamedBindFailure::Bind { refusal, .. } => lookup_answer(&refusal, project, branch)
            .or_else(|| args::bind_admission(&refusal))
            .unwrap_or_else(|| args::failed(refusal)),
    })
}

/// The answer of a named bind's own lookup, as [`resolve`] gives it: no
/// such project or Branch, or its failed read, also under a cleanup failure
/// that followed it (the lookup answered first). `None` for a later step.
fn lookup_answer(
    refusal: &crate::store::BindRefusal,
    project: &str,
    branch: &str,
) -> Option<SdkRefusal> {
    let mut error = &refusal.error;
    while let BindError::Cleanup { original, .. } = error {
        error = original;
    }
    match error {
        BindError::NoSuchProject(_) => Some(args::no_project(project)),
        BindError::NoSuchBranch(_) => Some(args::no_branch(branch)),
        // In phase Snapshot after the lookup began, a read is the lookup's.
        BindError::Read(error) if matches!(refusal.phase, BindPhase::Snapshot) => {
            Some(args::published(error.clone()))
        }
        _ => None,
    }
}

/// What a change run needs of its call besides the changes: the project
/// and Branch it writes, and the Commit `unchanged_since` resolved to.
struct Call<'c> {
    project: &'c str,
    branch: &'c str,
    since: Option<&'c super::guard::Since>,
}

/// Applies `changes` to the private Workspace: how many texts its edits
/// replaced, or the first refused change's refusal, after the changes
/// before it are finished in the overlay. The caller closes the Workspace
/// on any refusal.
fn change(
    workspace: &crate::store::BoundWorkspace,
    mut changes: Changes<'_, '_>,
    options: &WriteOptions<'_>,
    call: Call<'_>,
) -> Result<(u64, Option<Preview>), SdkRefusal> {
    let Call {
        project,
        branch,
        since,
    } = call;
    // The bound node's raw tree and markers: the private Workspace's overlay
    // already whiteouts a hidden path, so its absence there is ambiguous.
    // The base view distinguishes a hidden path (a `Removed` refusal for
    // `edit` and a cp source) from a genuinely absent one (`NoSuchPath`).
    // `rm` and `mv`-from read only the private overlay, where a hidden path is
    // already a whiteout, so they report it as absent: `NoSuchPath`, this
    // method table's wire spelling of §4.3's `NotFound` for those two calls.
    let base = workspace
        .snapshot()
        .map_err(crate::filesystem::change::mutation::failure)?;
    let node = crate::history::whiteout::node_of(&base);
    // #818 W1: the bound node's markers the bind kept answer without a read,
    // and the base tree opens only when a refusal asks. Without kept markers
    // the call reads both first, as before, so a failed read still refuses
    // every change (SPEC D16). The control reader opens with the tree.
    let tree = std::cell::OnceCell::new();
    let visibility = match workspace.kept_markers(node) {
        Some((serial, markers)) => Visibility::from_markers(serial, markers),
        None => {
            let visibility = Visibility::for_stack(
                &workspace.store,
                base.branch.stack,
                Visibility::node_serial(&workspace.store, node)?,
            )?;
            let _ = tree.set(open_tree(workspace, &base)?);
            visibility
        }
    };
    let opened = || -> Result<&(Arc<crate::store::StorePorts>, TreeTable), SdkRefusal> {
        match tree.get() {
            Some(opened) => Ok(opened),
            None => {
                let opened = open_tree(workspace, &base)?;
                Ok(tree.get_or_init(|| opened))
            }
        }
    };
    let removed = |path: &str| -> Result<Option<SdkRefusal>, SdkRefusal> {
        let (reader, tree) = opened()?;
        let exists = root::entry(reader, tree, path)?.is_some();
        Ok(exists
            .then(|| visibility.hidden(path))
            .flatten()
            .map(|frontier| Visibility::refusal(path, frontier)))
    };
    let mut mutation = Mutation::new(workspace)?;
    mutation.parent_floor = options.parent_floor;
    mutation.create_parents = options.create_parents;
    let (mut result, mut replaced) = (Ok(()), 0u64);
    let mut preview = options.show_changes.then(Preview::default);
    let mut sources = Sources::default();
    // Listed changes own their paths until the end of the call. Only
    // streamed records expire before the guard compares the snapshots.
    let guarded = since.is_some_and(|since| since.root != base.effective_root);
    let mut changed = Vec::new();
    for index in 0.. {
        // #818 W6: the next window of changes is planned before its first
        // one: of a listed call's, or those the source took together. A
        // failed plan read refuses at that change. A change refused before
        // any read is never planned over (`Mutation::plan`).
        let planned = match &mut changes {
            Changes::Listed(listed)
                if index % super::plan::PLAN_PATHS == 0 && index < listed.len() =>
            {
                let end = listed.len().min(index + super::plan::PLAN_PATHS);
                mutation.plan(&listed[index..end], false)
            }
            Changes::Listed(_) => Ok(()),
            Changes::Streamed { source, parse } => {
                let next: Vec<_> = source.ahead().into_iter().map(*parse).collect();
                mutation.plan(&next, true)
            }
        };
        let (record, parsed);
        let (change, source): (Result<&Change<'_>, SdkRefusal>, Option<&mut dyn Source>) =
            match &mut changes {
                Changes::Listed(listed) => match listed.get(index) {
                    Some(change) => (change.as_ref().map_err(Clone::clone), None),
                    None => break,
                },
                Changes::Streamed { source, parse } => match source.next() {
                    Ok(Some(value)) => {
                        record = value;
                        parsed = parse(&record);
                        (parsed.as_ref().map_err(Clone::clone), Some(&mut **source))
                    }
                    Ok(None) => break,
                    // a lost input is no change's refusal: nothing commits
                    Err(lost) => {
                        result = Err(lost);
                        break;
                    }
                },
            };
        let current = change.as_ref().ok().copied();
        result = planned
            .and(change)
            .and_then(|change| {
                if guarded && source.is_some() {
                    super::guard::changed(change, |path, deep| {
                        changed.push((std::borrow::Cow::Owned(path.to_owned()), deep));
                    });
                }
                match change {
                    Change::Write { path, .. } | Change::Streamed { path, .. }
                        if options.create && mutation.optional(path)?.is_some() =>
                    {
                        Err(super::guard::exists(path, branch, node))
                    }
                    _ => Ok(change),
                }
            })
            .and_then(|change| match change {
                Change::Write { path, bytes, mode } => mutation.write(path, bytes, *mode),
                Change::Streamed { path, mode } => match source {
                    Some(source) => mutation.write_stream(path, *mode, source),
                    None => Err(args::invalid("a streamed write needs its streamed input")),
                },
                Change::Edit {
                    path,
                    old,
                    new,
                    all,
                } => match mutation.edit(path, [old, new], *all, index, preview.as_mut()) {
                    Ok(count) => {
                        replaced += count;
                        Ok(())
                    }
                    Err(refusal) if refusal.code == "NoSuchPath" => match removed(path)? {
                        Some(hidden) => Err(hidden),
                        None => Err(refusal),
                    },
                    Err(refusal) => Err(refusal),
                },
                Change::Patch {
                    path,
                    action,
                    body,
                    mode,
                } => mutation.patch(path, *action, body, *mode, index, preview.as_mut()),
                Change::Mkdir { path, mode } => mutation.mkdir(path, *mode),
                Change::Chmod { path, mode } => mutation.chmod(path, *mode),
                // `rm` treats a hidden path as absent for the same reason.
                Change::Rm { path, recursive } => mutation.remove(path, *recursive),
                Change::Cp {
                    from,
                    to,
                    at: Some(at),
                    overwrite,
                } => {
                    let source = sources.get(&workspace.store, project, at)?;
                    mutation.copy_at(source, from, to, index as u64, *overwrite)
                }
                Change::Cp {
                    from,
                    to,
                    at: None,
                    overwrite,
                } => match mutation.copy(from, to, index as u64, *overwrite) {
                    Err(refusal) if refusal.code == "NoSuchPath" => match removed(from)? {
                        Some(hidden) => Err(hidden),
                        None => Err(refusal),
                    },
                    other => other,
                },
                // A hidden `from` is absent to the overlay, so `mv`-from answers
                // `NoSuchPath` (see the `NotFound` mapping above); unlike
                // `edit`/`cp`-from it does not consult the base view.
                Change::Mv { from, to } => mutation.rename(from, to),
            })
            .map_err(|e| at_change(e, index, current));
        if result.is_err() {
            break;
        }
    }
    if result.as_ref().is_err_and(|e| e.code == "Unknown") {
        return result.map(|()| (replaced, preview));
    }
    if let (Ok(()), Some(since)) = (&result, since) {
        let (reader, head) = opened()?;
        let sides = super::guard::Sides {
            reader,
            head,
            visibility: &visibility,
            head_root: base.effective_root,
        };
        if let Changes::Listed(listed) = changes {
            if guarded {
                for change in listed.iter().flatten() {
                    super::guard::changed(change, |path, deep| changed.push((path.into(), deep)));
                }
            }
        }
        result = super::guard::unchanged(&workspace.store, &sides, since, branch, node, changed);
    }
    // Finish even on a definite refusal. A later release failure must
    // not replace the first error and its change index, operation and path.
    result.and(mutation.finish())?;
    Ok((replaced, preview))
}

/// A refused change's refusal with the change named in its detail: its
/// `index` in the call's list, its `op`, and its `path` (a copy's or move's
/// `from`, with `to`), each unless the refusal names it already.
fn at_change(mut refusal: SdkRefusal, index: usize, change: Option<&Change<'_>>) -> SdkRefusal {
    let mut named = vec![("index", SdkValue::Int(index as i64))];
    let mut name = |op: &'static str, path: &str, to: Option<&str>| {
        named.push(("op", SdkValue::text(op)));
        named.push(("path", SdkValue::text(path)));
        named.extend(to.map(|to| ("to", SdkValue::text(to))));
    };
    match change {
        Some(Change::Write { path, .. } | Change::Streamed { path, .. }) => {
            name("write", path, None)
        }
        Some(Change::Edit { path, .. }) => name("edit", path, None),
        Some(Change::Patch { path, .. }) => name("patch", path, None),
        Some(Change::Mkdir { path, .. }) => name("mkdir", path, None),
        Some(Change::Chmod { path, .. }) => name("chmod", path, None),
        Some(Change::Rm { path, .. }) => name("rm", path, None),
        Some(Change::Cp { from, to, .. }) => name("cp", from, Some(to)),
        Some(Change::Mv { from, to }) => name("mv", from, Some(to)),
        None => {}
    }
    let mut fields = match std::mem::take(&mut refusal.detail) {
        SdkValue::Map(fields) => fields,
        _ => Vec::new(),
    };
    for (key, value) in named {
        if !fields.iter().any(|(held, _)| held == key) {
            fields.push((key.to_owned(), value));
        }
    }
    refusal.detail = SdkValue::Map(fields);
    refusal
}

/// The bound node's raw tree on the control reader, for the hidden-path check.
fn open_tree(
    workspace: &crate::store::BoundWorkspace,
    base: &layerfs_history::BranchSnapshot,
) -> Result<(Arc<crate::store::StorePorts>, TreeTable), SdkRefusal> {
    let reader = workspace.store.ports(base.scope);
    let tree = TreeTable::open(&*reader, FilesystemRootId(base.effective_root));
    Ok((reader, tree.map_err(args::content)?))
}

/// Closes the call's private Workspace and discards its overlay. The call has
/// its own answer by now, a landed Commit or a refusal, and a failure to clean
/// up after it says nothing about that, so it never replaces it.
fn close(service: &StoreService, workspace: &crate::store::BoundWorkspace) {
    let _ = crate::telemetry::timed("files.close", |_| service.release(workspace));
}
