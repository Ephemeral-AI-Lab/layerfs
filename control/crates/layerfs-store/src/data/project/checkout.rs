//! Directory checkouts: a Branch's tree as an ordinary folder, and the
//! folder's changes committed back, with no kernel mount.
//!
//! `project checkout` exports a Branch (or one Commit) into a folder and
//! records the checkout under `<home>/checkouts/`, keyed by the folder's real
//! path: its project, Branch, base Commit and a manifest of the exported
//! tree. `project sync` compares the folder with that manifest, and with the
//! base Commit exported again only when something differs, and commits the
//! differences to the Branch as one `file.apply`. Neither needs `/dev/fuse`
//! nor `CAP_SYS_ADMIN`, so both work in an unprivileged container where a
//! FUSE mount is refused.
use super::export::{run as export, ProjectExport};
use crate::data::branch::{get as branch_get, BranchGet};
use crate::data::file::{apply, Change, FileApply, Guard};
use layerfs_home::json;
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_home::reply::values::map_of;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// `project.checkout(project, directory, { branch, at })`.
#[derive(Clone, Debug)]
pub struct ProjectCheckout {
    /// The project, `<store>/<project>`.
    pub project: ProjectRef,
    /// The folder: absolute, absent or empty.
    pub directory: String,
    /// The Branch checked out; `main` when absent.
    pub branch: Option<String>,
    /// A Commit instead of the Branch's head.
    pub at: Option<String>,
}

/// `project.sync(project, directory, { branch, base, message, caller })`.
#[derive(Clone, Debug)]
pub struct ProjectSync {
    /// The project.
    pub project: ProjectRef,
    /// The checked-out folder.
    pub directory: String,
    /// The Branch committed to; the recorded one when absent.
    pub branch: Option<String>,
    /// The base Commit; the recorded one when absent.
    pub base: Option<String>,
    /// The Commit message.
    pub message: Option<String>,
    /// Who makes the Commit.
    pub caller: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
    Link,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    kind: Kind,
    mode: u32,
    size: u64,
    mtime: (i64, i64),
    target: Vec<u8>,
}

type Tree = BTreeMap<String, Entry>;

#[derive(Clone, Debug)]
struct Record {
    project: String,
    branch: String,
    base: String,
    manifest: Tree,
}

fn absolute_directory(text: &str) -> Result<PathBuf> {
    let path = PathBuf::from(text);
    if !path.is_absolute() {
        return Err(refused(
            "InvalidInput",
            "the directory must be an absolute path",
        ));
    }
    Ok(path)
}

/// The folder's real path, used as the record key.
fn real_path(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).map_err(|e| refused("NoSuchPath", format!("{}: {e}", path.display())))
}

fn record_path(home: &Path, real: &Path) -> PathBuf {
    let digest = Sha256::digest(real.as_os_str().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    home.join("checkouts").join(format!("{hex}.json"))
}

fn kind_text(kind: &Kind) -> &'static str {
    match kind {
        Kind::Dir => "dir",
        Kind::File => "file",
        Kind::Link => "symlink",
    }
}

fn bytes_value(bytes: &[u8]) -> SdkValue {
    match std::str::from_utf8(bytes) {
        Ok(text) => SdkValue::text(text),
        Err(_) => SdkValue::Bytes(bytes.to_vec()),
    }
}

fn save_record(home: &Path, real: &Path, record: &Record) -> Result<()> {
    let dir = home.join("checkouts");
    fs::create_dir_all(&dir).map_err(failed)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(failed)?;
    let manifest = record
        .manifest
        .iter()
        .map(|(path, e)| {
            let mut fields = vec![
                ("path".to_owned(), SdkValue::text(path)),
                ("type".to_owned(), SdkValue::text(kind_text(&e.kind))),
                ("mode".to_owned(), SdkValue::Int(e.mode as i64)),
                ("size".to_owned(), SdkValue::Int(e.size as i64)),
                ("mtime".to_owned(), SdkValue::Int(e.mtime.0)),
                ("mtime_ns".to_owned(), SdkValue::Int(e.mtime.1)),
            ];
            if e.kind == Kind::Link {
                fields.push(("target".to_owned(), bytes_value(&e.target)));
            }
            SdkValue::Map(fields)
        })
        .collect();
    let value = SdkValue::map([
        ("directory", SdkValue::text(real.to_string_lossy())),
        ("project", SdkValue::text(&record.project)),
        ("branch", SdkValue::text(&record.branch)),
        ("base", SdkValue::text(&record.base)),
        ("manifest", SdkValue::List(manifest)),
    ]);
    let path = record_path(home, real);
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&temp, json::print(&value)).map_err(failed)?;
    fs::rename(&temp, &path).map_err(failed)?;
    Ok(())
}

fn load_record(home: &Path, real: &Path) -> Result<Option<Record>> {
    let path = record_path(home, real);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failed(e)),
    };
    let value =
        json::parse(&text).map_err(|e| refused("Failed", format!("{}: {e:?}", path.display())))?;
    let field = |name: &str| value.get_text(name).unwrap_or_default().to_owned();
    let mut manifest = Tree::new();
    if let Some(SdkValue::List(items)) = value.get("manifest") {
        for item in items {
            let kind = match item.get_text("type") {
                Some("dir") => Kind::Dir,
                Some("symlink") => Kind::Link,
                _ => Kind::File,
            };
            let target = match item.get("target") {
                Some(SdkValue::Text(t)) => t.as_bytes().to_vec(),
                Some(SdkValue::Bytes(b)) => b.clone(),
                _ => Vec::new(),
            };
            manifest.insert(
                item.get_text("path").unwrap_or_default().to_owned(),
                Entry {
                    kind,
                    mode: item.get_int("mode").unwrap_or(0) as u32,
                    size: item.get_int("size").unwrap_or(0) as u64,
                    mtime: (
                        item.get_int("mtime").unwrap_or(0),
                        item.get_int("mtime_ns").unwrap_or(0),
                    ),
                    target,
                },
            );
        }
    }
    Ok(Some(Record {
        project: field("project"),
        branch: field("branch"),
        base: field("base"),
        manifest,
    }))
}

fn text_path(rel: &Path) -> Result<String> {
    let mut out = String::new();
    for part in rel.components() {
        let name = part.as_os_str().to_str().ok_or_else(|| {
            refused(
                "InvalidInput",
                format!("{}: a name that is not UTF-8", rel.display()),
            )
        })?;
        out.push('/');
        out.push_str(name);
    }
    Ok(out)
}

/// Walks `root` without following symbolic links.
fn scan(root: &Path) -> Result<Tree> {
    let mut tree = Tree::new();
    let meta = fs::symlink_metadata(root).map_err(failed)?;
    tree.insert("/".to_owned(), entry_of(root, &meta)?);
    let mut stack = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel)) = stack.pop() {
        for item in
            fs::read_dir(&dir).map_err(|e| refused("Failed", format!("{}: {e}", dir.display())))?
        {
            let item = item.map_err(failed)?;
            let path = item.path();
            let child_rel = rel.join(item.file_name());
            let meta = fs::symlink_metadata(&path).map_err(failed)?;
            let entry = entry_of(&path, &meta)?;
            if entry.kind == Kind::Dir {
                stack.push((path.clone(), child_rel.clone()));
            }
            tree.insert(text_path(&child_rel)?, entry);
        }
    }
    Ok(tree)
}

fn entry_of(path: &Path, meta: &fs::Metadata) -> Result<Entry> {
    let kind = if meta.file_type().is_symlink() {
        Kind::Link
    } else if meta.is_dir() {
        Kind::Dir
    } else if meta.is_file() {
        Kind::File
    } else {
        return Err(refused(
            "Unsupported",
            format!(
                "{}: only files, folders and symbolic links are committed",
                path.display()
            ),
        ));
    };
    let target = if kind == Kind::Link {
        fs::read_link(path)
            .map_err(failed)?
            .as_os_str()
            .as_bytes()
            .to_vec()
    } else {
        Vec::new()
    };
    Ok(Entry {
        kind,
        mode: meta.mode() & 0o7777,
        size: meta.size(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
        target,
    })
}

fn octal(mode: u32) -> String {
    format!("{mode:04o}")
}

fn change(fields: Vec<(&str, SdkValue)>) -> Change {
    Change {
        fields: fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
    }
}

fn depth(path: &str) -> usize {
    path.matches('/').count()
}

/// Whether `path` is below `dir`.
fn below(path: &str, dir: &str) -> bool {
    dir == "/" || path.starts_with(&format!("{dir}/"))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        make_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_writable(root: &Path) {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            make_writable(&entry.path());
        }
    }
}

/// Exports `commit` of `branch` into a new temporary folder beside `real`.
fn export_base(
    home: &Path,
    events: &mut Events<'_>,
    project: &ProjectRef,
    branch: &str,
    commit: &str,
    real: &Path,
) -> Result<TempDir> {
    let parent = real.parent().ok_or_else(|| {
        refused(
            "InvalidInput",
            "the directory must not be the filesystem root",
        )
    })?;
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = TempDir(parent.join(format!(".layerfs-base-{}-{n}", std::process::id())));
    if fs::symlink_metadata(&temp.0).is_ok() {
        return Err(refused("Exists", format!("{} exists", temp.0.display())));
    }
    let request = ProjectExport {
        project: project.clone(),
        destination: temp.0.to_string_lossy().into_owned(),
        branch: Some(branch.to_owned()),
        at: Some(commit.to_owned()),
        build_against: None,
        path: None,
    };
    export(home, events, &request)?;
    Ok(temp)
}

fn head_of(home: &Path, events: &mut Events<'_>, project: &str, branch: &str) -> Result<String> {
    let value = branch_get(
        home,
        events,
        &BranchGet {
            project: project.to_owned(),
            branch: branch.to_owned(),
        },
    )?;
    Ok(value.get_text("commit").unwrap_or_default().to_owned())
}

/// `project.checkout`.
pub fn checkout(home: &Path, events: &mut Events<'_>, request: &ProjectCheckout) -> Outcome {
    let directory = absolute_directory(&request.directory)?;
    let branch = request.branch.clone().unwrap_or_else(|| "main".to_owned());
    let answer = export(
        home,
        events,
        &ProjectExport {
            project: request.project.clone(),
            destination: request.directory.clone(),
            branch: Some(branch.clone()),
            at: request.at.clone(),
            build_against: None,
            path: None,
        },
    )?;
    let commit = answer.get_text("commit").unwrap_or_default().to_owned();
    let real = real_path(&directory)?;
    let manifest = scan(&real)?;
    let project = request.project.to_string();
    save_record(
        home,
        &real,
        &Record {
            project: project.clone(),
            branch: branch.clone(),
            base: commit.clone(),
            manifest,
        },
    )?;
    let mut fields = vec![
        ("directory", SdkValue::text(real.to_string_lossy())),
        ("project", SdkValue::text(&project)),
        ("branch", SdkValue::text(&branch)),
        ("commit", SdkValue::text(&commit)),
    ];
    for key in ["file_count", "size"] {
        if let Some(v) = answer.get(key) {
            fields.push((key, v.clone()));
        }
    }
    Ok(map_of(fields))
}

fn same_file(a: &Path, b: &Path) -> Result<bool> {
    let (mut a, mut b) = (
        fs::File::open(a).map_err(failed)?,
        fs::File::open(b).map_err(failed)?,
    );
    let (mut x, mut y) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = read_full(&mut a, &mut x)?;
        let m = read_full(&mut b, &mut y)?;
        if n != m || x[..n] != y[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

fn read_full(file: &mut fs::File, buf: &mut [u8]) -> Result<usize> {
    use std::io::Read;
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(failed(e)),
        }
    }
    Ok(filled)
}

fn local(root: &Path, path: &str) -> PathBuf {
    if path == "/" {
        root.to_path_buf()
    } else {
        root.join(&path[1..])
    }
}

/// The changes that turn the base tree into the folder's tree.
fn diff(folder: &Path, now: &Tree, base_dir: &Path, base: &Tree) -> Result<(Vec<Change>, u64)> {
    let mut removals: Vec<String> = Vec::new();
    let mut removed_dirs: Vec<String> = Vec::new();
    for (path, was) in base {
        if path == "/" {
            continue;
        }
        let gone = match now.get(path) {
            None => true,
            Some(is) => is.kind != was.kind,
        };
        if gone {
            // covered by a removed folder above it
            if removed_dirs.iter().any(|d| below(path, d)) {
                continue;
            }
            removals.push(path.clone());
            if was.kind == Kind::Dir && now.get(path).is_none_or(|n| n.kind != Kind::Dir) {
                removed_dirs.push(path.clone());
            }
        }
    }
    removals.sort_by_key(|p| depth(p));

    let mut writes: Vec<(String, bool)> = Vec::new(); // (path, new or replaced)
    let mut links: Vec<String> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut chmods: Vec<String> = Vec::new();
    for (path, is) in now {
        let was = base.get(path).filter(|w| w.kind == is.kind);
        match is.kind {
            Kind::Dir => {
                if path == "/" {
                    continue;
                }
                match was {
                    None => dirs.push(path.clone()),
                    Some(w) if w.mode != is.mode => chmods.push(path.clone()),
                    Some(_) => {}
                }
            }
            Kind::Link => match was {
                Some(w) if w.target == is.target => {}
                _ => links.push(path.clone()),
            },
            Kind::File => match was {
                None => writes.push((path.clone(), true)),
                Some(w) => {
                    // mtimes differ between a folder and a fresh export, so
                    // they only skip the comparison when size and time match
                    let differs = w.size != is.size
                        || ((w.mtime != is.mtime)
                            && !same_file(&local(folder, path), &local(base_dir, path))?);
                    if differs {
                        writes.push((path.clone(), false));
                    } else if w.mode != is.mode {
                        chmods.push(path.clone());
                    }
                }
            },
        }
    }
    dirs.sort_by_key(|p| depth(p));

    let mut changes = Vec::new();
    for path in &removals {
        changes.push(change(vec![
            ("op", SdkValue::text("rm")),
            ("path", SdkValue::text(path)),
            ("recursive", SdkValue::Bool(true)),
        ]));
    }
    for path in &dirs {
        let mode = now[path].mode;
        changes.push(change(vec![
            ("op", SdkValue::text("mkdir")),
            ("path", SdkValue::text(path)),
            ("mode", SdkValue::text(octal(mode))),
        ]));
    }
    // a removed link or file replaced by something else was removed above
    for path in &links {
        if base.get(path).is_some_and(|w| w.kind == Kind::Link) {
            changes.push(change(vec![
                ("op", SdkValue::text("rm")),
                ("path", SdkValue::text(path)),
            ]));
        }
        changes.push(change(vec![
            ("op", SdkValue::text("symlink")),
            ("path", SdkValue::text(path)),
            ("target", bytes_value(&now[path].target)),
        ]));
    }
    for (path, _) in &writes {
        let bytes =
            fs::read(local(folder, path)).map_err(|e| refused("Failed", format!("{path}: {e}")))?;
        let mode = now[path].mode;
        changes.push(change(vec![
            ("op", SdkValue::text("write")),
            ("path", SdkValue::text(path)),
            ("content", SdkValue::Bytes(bytes)),
            ("mode", SdkValue::text(octal(mode))),
        ]));
    }
    for path in &chmods {
        changes.push(change(vec![
            ("op", SdkValue::text("chmod")),
            ("path", SdkValue::text(path)),
            ("mode", SdkValue::text(octal(now[path].mode))),
        ]));
    }
    let count = (removals.len() + dirs.len() + links.len() + writes.len() + chmods.len()) as u64;
    Ok((changes, count))
}

/// Whether the folder still looks as the manifest recorded it.
fn untouched(now: &Tree, manifest: &Tree) -> bool {
    now.len() == manifest.len()
        && now.iter().all(|(path, is)| {
            manifest.get(path).is_some_and(|was| {
                was.kind == is.kind
                    && was.size == is.size
                    && was.mtime == is.mtime
                    && was.target == is.target
                    && (is.kind == Kind::Link || was.mode == is.mode)
            })
        })
}

/// `project.sync`.
pub fn sync(home: &Path, events: &mut Events<'_>, request: &ProjectSync) -> Outcome {
    let directory = absolute_directory(&request.directory)?;
    let real = real_path(&directory)?;
    let project = request.project.to_string();
    let record = load_record(home, &real)?;
    if let Some(record) = &record {
        if record.project != project {
            return Err(refused(
                "InvalidInput",
                format!(
                    "{} was checked out from {}, not {project}",
                    real.display(),
                    record.project
                ),
            ));
        }
    }
    let branch = request
        .branch
        .clone()
        .or_else(|| record.as_ref().map(|r| r.branch.clone()))
        .ok_or_else(|| {
            refused(
                "InvalidInput",
                format!(
                    "{} has no checkout record: give --branch and --base",
                    real.display()
                ),
            )
        })?;
    if branch == "main" {
        return Err(refused(
            "ReadOnly",
            "main moves only by `branch publish`: check out another Branch",
        ));
    }
    let base = request
        .base
        .clone()
        .or_else(|| record.as_ref().map(|r| r.base.clone()))
        .ok_or_else(|| {
            refused(
                "InvalidInput",
                format!("{} has no checkout record: give --base", real.display()),
            )
        })?;
    let now = scan(&real)?;
    let head = head_of(home, events, &project, &branch)?;
    let answer = |commit: &str, unchanged: bool, count: u64| {
        Ok(map_of(vec![
            ("commit", SdkValue::text(commit)),
            ("unchanged", SdkValue::Bool(unchanged)),
            ("changes", SdkValue::Int(count as i64)),
            ("branch", SdkValue::text(&branch)),
            ("base", SdkValue::text(commit)),
        ]))
    };
    let manifest_matches = record
        .as_ref()
        .is_some_and(|r| r.base == base && r.branch == branch && untouched(&now, &r.manifest));
    if manifest_matches && head == base {
        return answer(&base, true, 0);
    }
    let base_export = export_base(home, events, &request.project, &branch, &base, &real)?;
    let base_tree = scan(&base_export.0)?;
    let (changes, count) = diff(&real, &now, &base_export.0, &base_tree)?;
    if head != base {
        return Err(refused(
            "Conflict",
            format!(
                "Branch {branch} moved from {base} to {head} since the checkout; the folder's changes were not committed. Check the Branch out again into a new folder"
            ),
        ));
    }
    if changes.is_empty() {
        save_record(
            home,
            &real,
            &Record {
                project,
                branch: branch.clone(),
                base: base.clone(),
                manifest: now.clone(),
            },
        )?;
        return answer(&base, true, 0);
    }
    let result = apply(
        home,
        events,
        &FileApply {
            project: project.clone(),
            branch: branch.clone(),
            changes,
            guard: Guard {
                expected: Some(head.clone()),
                unchanged_since: None,
                message: Some(
                    request
                        .message
                        .clone()
                        .unwrap_or_else(|| format!("Sync {}", real.display())),
                ),
                caller: request.caller.clone(),
                parent_floor: None,
            },
        },
    )?;
    let commit = result.get_text("commit").unwrap_or(&head).to_owned();
    // the new manifest is the committed tree, exported again so modes and
    // times are the ones a checkout writes
    let manifest = scan(&export_base(home, events, &request.project, &branch, &commit, &real)?.0)?;
    save_record(
        home,
        &real,
        &Record {
            project,
            branch: branch.clone(),
            base: commit.clone(),
            manifest,
        },
    )?;
    let unchanged = result.get_bool("unchanged");
    answer(&commit, unchanged, count)
}
