//! `project.export(project, destination, { branch, at, path, on_progress })`:
//! the call, its three Store routes (`native` SQLite and PostgreSQL in
//! this process, SQLite behind a machine's worker) and the worker's side.
//! Its answer is the exported tree's counts (`file_count`, `size`,
//! `dir_count`, `symlink_count`) and the exported `commit` and `root`; its
//! progress events are `{ phase, done, total }` (`prepare`, `export`,
//! `finalize`, `done` the bytes written so far, `total` the pinned node's
//! recorded logical bytes, never below `done` and exact at `finalize`). A
//! worker sends that estimate in its `prepare` event, before any part.
//! With `path`, only that folder, file or symlink is exported: a folder
//! becomes the destination folder, a file or symlink the destination entry;
//! `total` is then the file's length, or null for a folder until `finalize`.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::lease;
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor, Worker};
use crate::admin::route::resolve::{self, Target};
use crate::data::project::frame::ExportFrame;
use crate::data::project::record::discovery::home_of;
use crate::data::project::record::project::ProjectRecord;
use crate::Result;
use layerfs_history::HistoryName;
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, invalid_input, refused, stopped, unsupported, Outcome};
use layerfs_home::reply::values::map_of;
use layerfs_protocol::sdk::unhex;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::history::MAIN;
use std::path::Path;

use super::destination::{check_destination, sweep_dead_staging, StagingOwner};
use super::walk::{pin_snapshot, stream_snapshot, Counts};
use super::writer::LocalWriter;

/// One `project.export(project, destination, { branch, at, on_progress })`.
pub struct ProjectExport {
    /// The project, `<store>/<project>`.
    pub project: ProjectRef,
    /// The local folder it is exported to: absolute, absent or empty.
    pub destination: String,
    /// The Branch whose snapshot is exported; `main` when absent.
    pub branch: Option<String>,
    /// The Commit of the Branch's history exported instead of its head: a
    /// full id or a prefix of 8 or more characters.
    pub at: Option<String>,
    /// The snapshot feeding the existing build, named by Commit or Layer id.
    pub build_against: Option<String>,
    /// The one folder, file or symlink exported instead of the whole tree:
    /// an absolute path in the project; `/` or absent for the whole tree.
    pub path: Option<String>,
}

/// What one export pins: its Branch and, when given, the Commit.
#[derive(Clone, Copy)]
struct Pin<'a> {
    branch: &'a str,
    at: Option<&'a str>,
    path: Option<&'a str>,
    build: Option<(&'a str, (i64, u32))>,
}

/// Summary of the pinned snapshot and exported tree counts.
struct SnapshotSummary {
    node: String,
    root: String,
    counts: Counts,
}

/// Runs `project.export(project, destination, { branch, at, on_progress })`.
pub fn run(home: &Path, context: &mut Events<'_>, request: &ProjectExport) -> Outcome {
    if context.stopped() {
        return Err(stopped(Some("prepare"), false, None));
    }
    let home = home.to_path_buf();
    let project = request.project.to_string();
    let project = project.as_str();
    let destination_text = request.destination.as_str();
    let branch = request.branch.as_deref().unwrap_or(MAIN);
    validate_branch_arg(branch)?;
    let path = export_path(request.path.as_deref())?;
    let build = if let Some(against) = request.build_against.as_deref() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(layerfs_store_service::lookup::failed)?;
        let seconds =
            i64::try_from(now.as_secs()).map_err(layerfs_store_service::lookup::failed)?;
        Some((against, (seconds, now.subsec_nanos())))
    } else {
        None
    };
    let pin = Pin {
        branch,
        at: request.at.as_deref(),
        path: path.as_deref(),
        build,
    };
    let destination = check_destination(&home, destination_text)?;
    let target = resolve::target(&home, project)?;
    ProjectRecord::read(&home, &target.store, &target.project)?
        .ok_or_else(|| refused("NoSuchProject", format!("no project {project}")))?;
    target.record.unblocked()?;
    let (lease, record) = lease::claim(&home, &target.store)?;
    sweep_dead_staging(&home, &target.store, record.binding());
    let owner = StagingOwner {
        home: &home,
        store: &target.store,
        binding: record.binding(),
    };
    let store_ref = record.store_ref()?.clone();
    let worker = match &store_ref {
        StoreRef::Postgres { .. } => None,
        StoreRef::Sqlite { .. } => match executor::plan(&home, &store_ref)? {
            Executor::Local => None,
            Executor::Worker(worker) => Some(worker),
        },
    };
    let summary = match worker {
        Some(worker) => export_on_worker(
            context,
            worker,
            &target,
            &record,
            owner,
            pin,
            &destination,
            lease,
        )?,
        // a sqlite Store on `native` or a PostgreSQL Store, in this process
        // under the lease
        None => {
            let _lease = lease;
            let open = OpenArgs::of_record(&home, &target.store, &record)?;
            let open = open.with_project(&target.project);
            let read_only = matches!(store_ref, StoreRef::Postgres { .. });
            export_in_process(
                context,
                &open,
                read_only,
                owner,
                &target.project,
                pin,
                &destination,
            )?
        }
    };
    Ok(build_result(summary))
}

/// The checked `path`; `None` for the whole tree (absent or `/`).
fn export_path(path: Option<&str>) -> Result<Option<String>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let path = layerfs_store_service::filesystem::path::path(path)?;
    Ok((path != "/").then_some(path))
}

/// Rejects invalid branch names and 66-char hex Commit/Layer identities before
/// any effect.
fn validate_branch_arg(branch: &str) -> Result<()> {
    if branch == MAIN {
        return Ok(());
    }
    if branch.len() == 66 && unhex(branch).is_some() {
        return Err(invalid_input(format!(
            "`{branch}` is a Commit or Layer identity; `branch` must name a Branch"
        )));
    }
    HistoryName::new(branch)
        .map_err(|_| invalid_input(format!("`{branch}` is not a valid Branch name")))?;
    Ok(())
}

fn export_in_process(
    context: &mut Events<'_>,
    open_args: &OpenArgs,
    read_only_pg: bool,
    owner: StagingOwner<'_>,
    project: &str,
    pin: Pin<'_>,
    dest: &Path,
) -> Result<SnapshotSummary> {
    if context.stopped() {
        return Err(stopped(Some("prepare"), false, None));
    }
    let mut body = |service: &layerfs_store_service::StoreService| {
        let mut pinned = pin_snapshot(service, project, pin.branch, pin.at, pin.path, pin.build)?;
        if context.stopped() {
            return Err(stopped(Some("prepare"), false, None));
        }
        let entry = pinned.entry().map(<[u8]>::to_vec);
        let mut writer = LocalWriter::start(context, owner, dest, pinned.total, entry)?;
        let counts = stream_snapshot(&mut pinned, &mut |part| {
            if context.stopped() {
                return Err(stopped(Some("export"), false, None));
            }
            writer.write_part(context, part)
        })?;
        let counts = writer.finish(context, dest, counts)?;
        Ok(SnapshotSummary {
            node: pinned.node,
            root: pinned.root,
            counts,
        })
    };
    if read_only_pg {
        // Trigger FirstRead::Context so open_reader prepares call_texts(schema)
        // in the schema-check round trip with one read-only PG connection.
        let branch = if pin.at.is_none() { pin.branch } else { MAIN };
        let first_args = map_of(vec![
            ("project", SdkValue::text(project)),
            ("branch", SdkValue::text(branch)),
        ]);
        let service = crate::admin::open::service::open_postgres_read(
            open_args,
            Some(("file.read", &first_args)),
        )?;
        let result = body(&service);
        drop(service);
        result
    } else {
        crate::admin::open::service::with_service(open_args, |service| body(service))
    }
}

#[allow(clippy::too_many_arguments)]
fn export_on_worker(
    context: &mut Events<'_>,
    mut worker: Worker,
    target: &Target,
    record: &StoreRecord,
    owner: StagingOwner<'_>,
    pin: Pin<'_>,
    dest: &Path,
    _lease: lease::Lease,
) -> Result<SnapshotSummary> {
    if context.stopped() {
        return Err(stopped(Some("prepare"), false, None));
    }
    let request = ExportFrame {
        store: layerfs_home::names::StoreName::parse(&target.store)?,
        project: target.project.clone(),
        branch: Some(pin.branch.to_owned()),
        at: pin.at.map(str::to_owned),
        path: pin.path.map(str::to_owned),
        build: pin.build.map(|(against, time)| (against.to_owned(), time)),
        store_record: Some(record.to_record().clone()),
    }
    .encode();
    let mut writer: Option<LocalWriter> = None;
    // the worker's `prepare` event names the estimate, and the one entry
    // when the path is a file or symlink, before any part
    let mut total = None;
    let mut entry: Option<Vec<u8>> = None;
    // a local failure refuses the event: the connection closes and the
    // worker stops streaming at its next part
    let value = worker.call_until("project.export", request, &mut |event| {
        if context.stopped() {
            let phase = if writer.is_some() {
                "export"
            } else {
                "prepare"
            };
            return Err(stopped(Some(phase), false, None));
        }
        let part = match event.get("part") {
            Some(SdkValue::Bytes(part)) => Some(part),
            _ if event.get_text("phase") == Some("prepare") => {
                total = event.get_int("total").and_then(|n| u64::try_from(n).ok());
                if let Some(SdkValue::Bytes(name)) = event.get("entry") {
                    entry = Some(name.clone());
                }
                None
            }
            _ => return Ok(()),
        };
        let w = match writer.as_mut() {
            Some(w) => w,
            None => writer.insert(LocalWriter::start(
                context,
                owner,
                dest,
                total,
                entry.clone(),
            )?),
        };
        match part {
            Some(part) => w.write_part(context, part),
            None => Ok(()),
        }
    })?;
    if context.stopped() {
        return Err(stopped(Some("export"), false, None));
    }
    if pin.build.is_some() && !value.get_bool("build_times") {
        return Err(unsupported("worker did not apply export build timestamps"));
    }
    if pin.path.is_some() && value.get_text("path") != pin.path {
        return Err(unsupported("worker did not apply the export path"));
    }
    let expected = worker_counts(&value)?;
    let w = match writer {
        Some(w) => w,
        None => LocalWriter::start(context, owner, dest, total, entry)?,
    };
    let counts = w.finish(context, dest, expected)?;
    Ok(SnapshotSummary {
        node: value.get_text("node").unwrap_or("").to_owned(),
        root: value.get_text("root").unwrap_or("").to_owned(),
        counts,
    })
}

/// Worker side of `project.export`: opens the SQLite Store under `root`, pins
/// the Branch snapshot once and streams bounded `tree::Record` parts back to
/// the caller through `events`.
pub fn in_worker(
    root: &Path,
    request: &ExportFrame,
    events: &mut dyn FnMut(SdkValue) -> Result<()>,
) -> Outcome {
    let root = home_of(Some(root))?;
    let store = request.store.as_str();
    let project = request.project.as_str();
    let branch = request.branch.as_deref().unwrap_or(MAIN);
    validate_branch_arg(branch)?;
    let path = export_path(request.path.as_deref())?;
    let _lease = lease::hold_worker(&root, store)?;
    let open = OpenArgs::in_root(&root, store, request.store_record.clone()).with_project(project);
    crate::admin::open::service::with_service(&open, |service| {
        let build = request
            .build
            .as_ref()
            .map(|(against, time)| (against.as_str(), *time));
        let at = request.at.as_deref();
        let mut pinned = pin_snapshot(service, project, branch, at, path.as_deref(), build)?;
        let total = pinned.total.map_or(SdkValue::Null, |total| {
            SdkValue::Int(i64::try_from(total).unwrap_or(i64::MAX))
        });
        let mut prepare = vec![("phase", SdkValue::text("prepare")), ("total", total)];
        prepare.extend(
            pinned
                .entry()
                .map(|name| ("entry", SdkValue::Bytes(name.to_vec()))),
        );
        events(map_of(prepare))?;
        let counts = stream_snapshot(&mut pinned, &mut |part| {
            events(SdkValue::map([("part", SdkValue::Bytes(part.to_vec()))]))
        })?;
        let mut answer = vec![
            ("snapshot", SdkValue::text(&pinned.label)),
            ("node", SdkValue::text(&pinned.node)),
            ("root", SdkValue::text(&pinned.root)),
            ("build_times", SdkValue::Bool(build.is_some())),
            ("files", SdkValue::Int(counts.files as i64)),
            ("directories", SdkValue::Int(counts.directories as i64)),
            ("symlinks", SdkValue::Int(counts.symlinks as i64)),
            ("bytes", SdkValue::Int(counts.bytes as i64)),
        ];
        answer.extend(path.as_deref().map(|path| ("path", SdkValue::text(path))));
        Ok(map_of(answer))
    })
}

/// The call's answer: the exported tree's counts and the pinned node.
fn build_result(summary: SnapshotSummary) -> SdkValue {
    let count = |n: u64| SdkValue::Int(i64::try_from(n).unwrap_or(i64::MAX));
    SdkValue::map([
        ("file_count", count(summary.counts.files)),
        ("size", count(summary.counts.bytes)),
        ("dir_count", count(summary.counts.directories)),
        ("symlink_count", count(summary.counts.symlinks)),
        ("commit", SdkValue::Text(summary.node)),
        ("root", SdkValue::Text(summary.root)),
    ])
}

fn worker_counts(value: &SdkValue) -> Result<Counts> {
    let take = |field: &str| -> Result<u64> {
        value
            .get_int(field)
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| {
                failed(format_args!(
                    "worker project.export reply is missing valid `{field}` count"
                ))
            })
    };
    Ok(Counts {
        files: take("files")?,
        directories: take("directories")?,
        symlinks: take("symlinks")?,
        bytes: take("bytes")?,
    })
}
