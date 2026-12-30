//! The call log (#659): `trace/calls.jsonl`, one JSON line per public
//! call, written by the calling process when the call ends. A line is
//! appended with one `write` on a file opened with `O_APPEND` and closed
//! again, so a long-lived process never writes into a rotated or reset
//! file. Past 16 MiB the file rotates once to `calls.1.jsonl`, under a
//! non-blocking `flock` on `trace/calls.lock`; reset takes the same lock,
//! waiting, truncates `calls.jsonl` in place and removes `calls.1.jsonl`.
//! A line that cannot be written is dropped: it changes no outcome and is
//! not retried. `LAYERFS_LOGS=0` turns the log off for the process.
//!
//! `home.log` reads the two files by cursor with the pair reader of
//! [`crate::log::tail`], which the log calls of a machine and a Sandbox share,
//! and answers each stored line as a row of the call surface (2.0): the
//! stored format, `{ v, at, ms, client, argv, outcome, kind?, commit?,
//! layer?, tag?, caller?, workspace?, workspace_id?, sandbox?, exit_code?,
//! fast_forward? }`, does not change.
//!
//! The lines of `log/*.jsonl` rotate the same way ([`rotate`], under
//! `log/rotate.lock`; layerfs-project#180), all but `log/uncertain.jsonl`.
use crate::disk::layout::{detect, Layout};
use crate::disk::paths;
#[cfg(windows)]
use crate::disk::windows;
use crate::json;
#[cfg(unix)]
use crate::lock::flock;
use crate::log::rotate as log_file;
use crate::log::tail::{Backward, Cursor, Identity, Pair};
use crate::reply::outcome::{failed, public_code, refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
#[cfg(unix)]
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::io::{BufRead, BufReader};
use std::io::{ErrorKind, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

/// The size past which `calls.jsonl` rotates to `calls.1.jsonl`, as every
/// log does.
pub const ROTATE_AT: u64 = log_file::ROTATE_AT;
/// The page `home.log` answers when no limit is given.
pub const DEFAULT_LIMIT: i64 = 200;
/// The largest page `home.log` answers.
pub const MAX_LIMIT: i64 = 1000;
/// The size past which a page ends early with a cursor, in bytes of its
/// lines as stored: 1 MiB, so a page of [`MAX_LIMIT`] lines of a few
/// hundred bytes each is whole.
pub const PAGE_BYTES: usize = 1 << 20;
/// The longest tag a line carries, in bytes.
pub const MAX_TAG: usize = 128;

/// Whether this process writes the call log: on unless `LAYERFS_LOGS=0`.
pub fn enabled() -> bool {
    std::env::var_os("LAYERFS_LOGS").is_none_or(|value| value != "0")
}

/// `tag` when a line may carry it: at most [`MAX_TAG`] bytes, not empty,
/// and no control characters; else none.
pub fn tag(tag: &str) -> Option<String> {
    (!tag.is_empty() && tag.len() <= MAX_TAG && !tag.chars().any(char::is_control))
        .then(|| tag.to_owned())
}

/// Appends `line` to the call log of `home`, best effort. Nothing is
/// written in a folder that is not a home of this build's layout (one with
/// no `layerfs.json`, or a foreign folder, whose calls are refused),
/// and the home itself is never created here.
pub fn append(home: &Path, line: &SdkValue) {
    if !matches!(detect(home), Ok(Layout::Current(_))) {
        return;
    }
    let dir = paths::trace_dir(home);
    #[cfg(windows)]
    let Ok(_folders) = windows::folders(&dir, true) else {
        return;
    };
    #[cfg(unix)]
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(_) => return,
    }
    let mut text = json::print(line);
    text.push('\n');
    #[cfg(windows)]
    let file = windows::append(&paths::calls_file(home));
    #[cfg(unix)]
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(paths::calls_file(home));
    let Ok(mut file) = file else {
        return;
    };
    // one write: a line is whole or absent, never interleaved
    match file.write(text.as_bytes()) {
        Ok(written) if written == text.len() => {}
        _ => return,
    }
    let size = file.metadata().map_or(0, |meta| meta.len());
    drop(file);
    if size > ROTATE_AT {
        rotate(&paths::calls_lock(home), &paths::calls_file(home));
    }
}

/// Renames the log `file` to its `.1` (`calls.jsonl` to `calls.1.jsonl`)
/// when it is past [`ROTATE_AT`] and this process gets the lock file
/// `lock` without waiting; a writer that does not get it skips rotation.
/// For logs whose writers open, append one line and close.
#[cfg(unix)]
pub(crate) fn rotate(lock: &Path, file: &Path) {
    let Ok(lock) = open_lock(lock) else {
        return;
    };
    if !matches!(flock::try_lock(&lock, true), Ok(true)) {
        return;
    }
    // another holder may have rotated it since this writer's append
    let _ = log_file::rotate(file, ROTATE_AT);
    flock::unlock(&lock);
}

#[cfg(windows)]
pub(crate) fn rotate(lock: &Path, file: &Path) {
    let Ok(_guard) = windows::exclusive(lock, false) else {
        return;
    };
    let Ok(_dirs) = windows::parents(file, false) else {
        return;
    };
    if windows::check_destination(file).is_ok()
        && windows::check_destination(&log_file::rotated(file)).is_ok()
    {
        let _ = log_file::rotate(file, ROTATE_AT);
    }
}

/// Reset needs file identity checks before removing a rotated file.
#[cfg(windows)]
pub fn reset(_home: &Path) -> Result<u64, SdkRefusal> {
    Err(refused(
        "Unsupported",
        "NOT_CLEANED Windows log files retained",
    ))
}

#[cfg(unix)]
fn open_lock(lock: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock)
}

/// Clears the call log: truncates `calls.jsonl` in place and removes
/// `calls.1.jsonl` under the lock, and answers how many lines both files
/// held. A line written meanwhile lands before or after the reset.
#[cfg(unix)]
pub fn reset(home: &Path) -> Result<u64, SdkRefusal> {
    if !paths::trace_dir(home).is_dir() {
        return Ok(0);
    }
    let lock = open_lock(&paths::calls_lock(home)).map_err(failed)?;
    flock::lock(&lock).map_err(failed)?;
    let cleared = clear(home);
    flock::unlock(&lock);
    cleared
}

#[cfg(unix)]
fn clear(home: &Path) -> Result<u64, SdkRefusal> {
    let current = paths::calls_file(home);
    let rotated = paths::calls_rotated(home);
    let removed = count(&current)? + count(&rotated)?;
    match OpenOptions::new().write(true).open(&current) {
        Ok(file) => file.set_len(0).map_err(failed)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    match fs::remove_file(&rotated) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    Ok(removed)
}

/// The lines `path` holds, torn ones included; none when it is absent.
#[cfg(unix)]
fn count(path: &Path) -> Result<u64, SdkRefusal> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(failed(error)),
    };
    let mut lines = 0;
    for line in BufReader::new(file).split(b'\n') {
        if !line.map_err(failed)?.is_empty() {
            lines += 1;
        }
    }
    Ok(lines)
}

/// Which lines `home.log` answers; every field given must match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    /// `family` or `family.call`.
    pub call: Option<String>,
    /// A project the line's `argv` names.
    pub project: Option<String>,
    /// `cli`, `node` or `rust` (a line written before the Python binding was
    /// removed may say `python`).
    pub client: Option<String>,
    /// An exact tag, or a prefix ending in `:`.
    pub tag: Option<String>,
    /// A Store: lines that named one of its projects (`<store>/<name>`),
    /// or the Store itself as the Store argument of a `store` or `backup`
    /// call or as the value of `--store`.
    pub store: Option<String>,
    /// An outcome word (`ok`, `committed`, `refused`) or a refusal code.
    pub outcome: Option<String>,
    /// Callers, comma-separated: the whole caller, or a prefix ending in
    /// `_` which also matches the bare name without the `_`.
    pub by: Option<String>,
    /// A Workspace handle (`<sandbox>:<name>`) or record id (64 hex).
    pub workspace: Option<String>,
    /// Callers to leave out, comma-separated, each matched as in `by`; a
    /// line with no caller stays.
    pub not_by: Option<String>,
    /// Tags to leave out: each a whole tag, or a prefix ending in `:`; a
    /// line with no tag stays.
    pub not_tag: Vec<String>,
    /// Only lines made with no tag.
    pub untagged: bool,
    /// Only calls of the write class: the classifier [`page`] is given
    /// says which calls change state.
    pub writes: bool,
    /// Lines whose `at` is at or after this time (ms).
    pub since: Option<i64>,
}

/// Checks the `not_tag` entries: each 1 to [`MAX_TAG`] bytes, no control
/// character, as a line's tag is.
pub fn checked_not_tag(tags: &[String]) -> Result<(), SdkRefusal> {
    match tags.iter().all(|entry| tag(entry).is_some()) {
        true => Ok(()),
        false => Err(refused(
            "InvalidInput",
            format!("`not_tag` names tags: each 1 to {MAX_TAG} bytes, no control character"),
        )),
    }
}

/// Whether `tag` is `want`, or starts with `want` when `want` ends in `:`.
fn tag_matches(want: &str, tag: &str) -> bool {
    match want.ends_with(':') {
        true => tag.starts_with(want),
        false => tag == want,
    }
}

/// Whether a line's `argv` names Store `store`: a project word of it
/// (`<store>/<name>`), the value of `--store`, or the Store argument of a
/// `store` or `backup` call. A logged `argv` puts the positionals first, in
/// table order, so that argument is the first word after a `store` call
/// (when it is no option), the first after `backup create` and the third
/// after `backup restore`; a machine or bucket of the same name is no match.
fn names_store(argv: &[&str], store: &str) -> bool {
    let at = match (argv.first(), argv.get(1)) {
        (Some(&"store"), _) | (Some(&"backup"), Some(&"create")) => Some(2),
        (Some(&"backup"), Some(&"restore")) => Some(4),
        _ => None,
    };
    if at.and_then(|at| argv.get(at)) == Some(&store) {
        return true;
    }
    let mut after_flag = false;
    for word in argv.iter().skip(2) {
        let project = word.split_once('/').is_some_and(|(name, _)| name == store)
            && crate::names::project(word).is_ok();
        if project || (after_flag && *word == store) {
            return true;
        }
        after_flag = *word == "--store";
    }
    false
}

/// Checks a `--by` filter and answers its normalized form: entries split on
/// commas and trimmed, joined with one comma. Each entry is one caller: 1
/// to 255 bytes, no control character.
pub fn checked_by(by: &str) -> Result<String, SdkRefusal> {
    let entries: Vec<&str> = by.split(',').map(str::trim).collect();
    let valid = entries.iter().all(|entry| {
        !entry.is_empty() && entry.len() <= 255 && !entry.chars().any(char::is_control)
    });
    match valid {
        true => Ok(entries.join(",")),
        false => Err(refused(
            "InvalidInput",
            "`by` names callers, comma-separated: each 1 to 255 bytes, no control character",
        )),
    }
}

/// Whether `caller` matches one entry of a `--by` filter: the whole caller,
/// or when the entry ends in `_` a prefix of the caller — the bare name
/// without the `_` included, so `dsh_<root>_` matches the root and its
/// subagents.
pub fn by_matches(filter: &str, caller: Option<&str>) -> bool {
    let Some(caller) = caller else {
        return false;
    };
    filter
        .split(',')
        .map(str::trim)
        .any(|entry| match entry.strip_suffix('_') {
            Some(bare) => caller.starts_with(entry) || caller == bare,
            None => caller == entry,
        })
}

/// The call a cursor of this reader belongs to; one given to another call,
/// or another call's given here, is refused.
const CURSOR_FOR: &str = "home.log";

/// The filter's text fields with their names, in one order for the cursor.
const TEXT_FILTERS: [&str; 9] = [
    "call",
    "project",
    "client",
    "tag",
    "store",
    "outcome",
    "by",
    "workspace",
    "not_by",
];

impl Filter {
    fn text(&mut self, name: &str) -> &mut Option<String> {
        match name {
            "call" => &mut self.call,
            "project" => &mut self.project,
            "client" => &mut self.client,
            "tag" => &mut self.tag,
            "store" => &mut self.store,
            "outcome" => &mut self.outcome,
            "by" => &mut self.by,
            "not_by" => &mut self.not_by,
            _ => &mut self.workspace,
        }
    }

    /// Refuses a `store` that is no Store name, a tag and `untagged`
    /// together, and a `not_tag` entry no tag can be.
    fn check(&self) -> Result<(), SdkRefusal> {
        if let Some(store) = &self.store {
            crate::names::name("Store", store)
                .map_err(|why| refused("InvalidInput", format!("home.log: {why}")))?;
        }
        if self.untagged && self.tag.is_some() {
            return Err(refused(
                "InvalidInput",
                "home.log: give `tag` or `untagged`, not both",
            ));
        }
        checked_not_tag(&self.not_tag)
    }

    /// Whether the stored `line`, answered as `row`, is one of these;
    /// `writes` says whether a call (`family.call`) is of the write class.
    fn matches(&self, line: &SdkValue, row: &SdkValue, writes: fn(&str) -> bool) -> bool {
        let argv = words(line);
        let same_call = |a: &str, b: &str| a.replace('-', "_") == b.replace('-', "_");
        if let Some(named) = &self.call {
            let (family, call) = match named.split_once('.') {
                Some((family, call)) => (family, Some(call)),
                None => (named.as_str(), None),
            };
            if argv.first() != Some(&family) {
                return false;
            }
            if let Some(call) = call {
                if !argv.get(1).is_some_and(|word| same_call(word, call)) {
                    return false;
                }
            }
        }
        if let Some(project) = &self.project {
            if !argv.iter().skip(2).any(|word| word == project) {
                return false;
            }
        }
        if let Some(store) = &self.store {
            if !names_store(&argv, store) {
                return false;
            }
        }
        if self.writes && !row.get_text("call").is_some_and(writes) {
            return false;
        }
        if let Some(client) = &self.client {
            if line.get_text("client") != Some(client.as_str()) {
                return false;
            }
        }
        if let Some(outcome) = &self.outcome {
            let want = Some(outcome.as_str());
            if row.get_text("outcome") != want && row.get_text("error") != want {
                return false;
            }
        }
        let tag = line.get_text("tag");
        if let Some(want) = &self.tag {
            if !tag.is_some_and(|tag| tag_matches(want, tag)) {
                return false;
            }
        }
        if self.untagged && tag.is_some() {
            return false;
        }
        if let Some(tag) = tag {
            if self.not_tag.iter().any(|want| tag_matches(want, tag)) {
                return false;
            }
        }
        if let Some(by) = &self.by {
            if !by_matches(by, line.get_text("caller")) {
                return false;
            }
        }
        if let Some(not_by) = &self.not_by {
            if by_matches(not_by, line.get_text("caller")) {
                return false;
            }
        }
        if let Some(workspace) = &self.workspace {
            let named = line.get_text("workspace") == Some(workspace.as_str())
                || line.get_text("workspace_id") == Some(workspace.as_str());
            if !named {
                return false;
            }
        }
        match self.since {
            Some(since) => line.get_int("at").is_some_and(|at| at >= since),
            None => true,
        }
    }

    /// The filters as a cursor carries them, in one order.
    fn fields(&self) -> Vec<(&'static str, SdkValue)> {
        let mut this = self.clone();
        let mut fields: Vec<(&'static str, SdkValue)> = (TEXT_FILTERS.iter())
            .map(|name| {
                (
                    *name,
                    this.text(name)
                        .take()
                        .map_or(SdkValue::Null, SdkValue::Text),
                )
            })
            .collect();
        // one order, so the same tags given in another order continue
        let mut not_tag = self.not_tag.clone();
        not_tag.sort();
        not_tag.dedup();
        let not_tag = not_tag.into_iter().map(SdkValue::Text);
        fields.extend([
            (
                "not_tag",
                match self.not_tag.is_empty() {
                    true => SdkValue::Null,
                    false => SdkValue::List(not_tag.collect()),
                },
            ),
            ("untagged", flag(self.untagged)),
            ("writes", flag(self.writes)),
            ("since", self.since.map_or(SdkValue::Null, SdkValue::Int)),
        ]);
        fields
    }

    /// The `next_cursor` of a page that ended at `last`: the place and
    /// these filters, as one opaque word ([`crate::reply::cursor`]).
    fn cursor(&self, last: &Cursor) -> String {
        crate::reply::cursor::make(CURSOR_FOR, SdkValue::Text(last.text()), &self.fields())
    }

    /// The place `cursor` names and the filters of the call that made it,
    /// which this call continues: a filter given again must be the same.
    fn resume(&self, cursor: &str) -> Result<(Cursor, Filter), SdkRefusal> {
        let made = crate::reply::cursor::resume(CURSOR_FOR, cursor, &self.fields())?;
        let place = match made.place() {
            SdkValue::Text(text) => Cursor::parse(text),
            _ => None,
        }
        .ok_or_else(stale)?;
        let since = match made.get("since") {
            SdkValue::Int(since) => Some(since),
            _ => None,
        };
        let not_tag = match made.get("not_tag") {
            SdkValue::List(tags) => (tags.iter())
                .filter_map(|tag| match tag {
                    SdkValue::Text(text) => Some(text.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut carried = Filter {
            not_tag,
            untagged: made.get("untagged") == SdkValue::Bool(true),
            writes: made.get("writes") == SdkValue::Bool(true),
            since,
            ..Filter::default()
        };
        for name in TEXT_FILTERS {
            *carried.text(name) = made.text(name).map(str::to_owned);
        }
        Ok((place, carried))
    }
}

/// A flag as a cursor carries it: true, or left out.
fn flag(set: bool) -> SdkValue {
    match set {
        true => SdkValue::Bool(true),
        false => SdkValue::Null,
    }
}

/// A stored line's `argv` words.
fn words(line: &SdkValue) -> Vec<&str> {
    match line.get("argv") {
        Some(SdkValue::List(words)) => words
            .iter()
            .map(|word| match word {
                SdkValue::Text(text) => text.as_str(),
                _ => "",
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// `UpToDate` as `up_to_date`: a stored result word as an outcome word.
fn outcome_word(kind: &str) -> String {
    let mut word = String::with_capacity(kind.len() + 4);
    for (at, c) in kind.chars().enumerate() {
        if c.is_ascii_uppercase() && at > 0 {
            word.push('_');
        }
        word.push(c.to_ascii_lowercase());
    }
    word
}

/// One stored line as `home.log` answers it: `{ call, outcome, logged_at,
/// project, error, duration_ms, client, argv, commit, tag }`. `call` and
/// `project` come from the line's `argv`; a refused call's `outcome` is
/// `refused` and its code, folded to a public one, is `error`; any other
/// call's `outcome` is its result's word, `ok` when it had none.
fn row(line: &SdkValue) -> SdkValue {
    let argv = words(line);
    let call = match (argv.first(), argv.get(1)) {
        (Some(family), Some(call)) => {
            SdkValue::Text(format!("{family}.{}", call.replace('-', "_")))
        }
        (Some(family), None) => SdkValue::text(*family),
        _ => SdkValue::Null,
    };
    let project = argv
        .iter()
        .skip(2)
        .find(|word| !word.starts_with('-') && crate::names::project(word).is_ok());
    let (outcome, error) = match line.get_text("outcome") {
        Some("ok") | None => (
            line.get_text("kind").map_or("ok".to_owned(), outcome_word),
            SdkValue::Null,
        ),
        Some(code) => ("refused".to_owned(), SdkValue::text(public_code(code))),
    };
    let copied = |name: &str| line.get(name).cloned().unwrap_or_default();
    SdkValue::map([
        ("call", call),
        ("outcome", SdkValue::Text(outcome)),
        (
            "logged_at",
            line.get_int("at").map_or(SdkValue::Null, |at| {
                SdkValue::Text(crate::reply::time::iso(at))
            }),
        ),
        ("project", SdkValue::opt_text(project.copied())),
        ("error", error),
        ("duration_ms", copied("ms")),
        ("client", copied("client")),
        ("argv", copied("argv")),
        ("commit", copied("commit")),
        ("tag", copied("tag")),
        ("caller", copied("caller")),
        ("workspace", copied("workspace")),
        ("workspace_id", copied("workspace_id")),
        ("sandbox", copied("sandbox")),
        ("exit_code", copied("exit_code")),
        ("fast_forward", copied("fast_forward")),
    ])
}

/// The facts of one running call its log line carries beyond the `argv`:
/// the checked caller, the Workspace handle the call named (or a mount
/// answered), the Workspace record id a route resolved, and the Sandbox.
/// Noted along the call's route and taken when the line is written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallFacts {
    /// The caller the call was checked with; absent when it was refused
    /// before the caller was read.
    pub caller: Option<String>,
    /// The Workspace handle, `<sandbox>:<name>`.
    pub workspace: Option<String>,
    /// The Workspace record id, 64 hex.
    pub workspace_id: Option<String>,
    /// The Sandbox the call names or runs against.
    pub sandbox: Option<String>,
}

thread_local! {
    static CALL_FACTS: std::cell::RefCell<CallFacts> =
        const { std::cell::RefCell::new(CallFacts {
            caller: None,
            workspace: None,
            workspace_id: None,
            sandbox: None,
        }) };
}

fn note(with: impl FnOnce(&mut CallFacts)) {
    CALL_FACTS.with(|facts| with(&mut facts.borrow_mut()));
}

/// Notes the caller a call was checked with, for its call-log line.
pub fn note_caller(caller: &str) {
    note(|facts| facts.caller = Some(caller.to_owned()));
}

/// Notes the Workspace handle a call names or a mount answers.
pub fn note_workspace(workspace: &str) {
    note(|facts| facts.workspace = Some(workspace.to_owned()));
}

/// Notes the Workspace record id the route resolved the handle to.
pub fn note_workspace_id(id: &str) {
    note(|facts| facts.workspace_id = Some(id.to_owned()));
}

/// Notes the Sandbox a call names or runs against.
pub fn note_sandbox(sandbox: &str) {
    note(|facts| facts.sandbox = Some(sandbox.to_owned()));
}

/// Takes the running call's noted facts for its log line, clearing them
/// for the next call on this thread.
pub fn take_call_facts() -> CallFacts {
    CALL_FACTS.with(|facts| std::mem::take(&mut *facts.borrow_mut()))
}

/// One page of the call log, newest first across `calls.jsonl` then
/// `calls.1.jsonl`: `{ items, next_cursor, skipped }`, `next_cursor` null at
/// the end. `cursor` is a previous page's `next_cursor`: it carries that
/// call's filters, and after a rotation or reset it is stale and refused
/// `InvalidInput`. A page holds `limit` matching lines and ends early, with
/// a cursor, only past [`PAGE_BYTES`] of stored lines; the filters are
/// applied while the files are read, so a filtered page is never short
/// for want of a scan. `writes` says whether a call (`family.call`) is of
/// the write class, for [`Filter::writes`]. A line that does not parse is
/// counted in `skipped`, not answered.
pub fn page(
    home: &Path,
    filter: &Filter,
    cursor: Option<&str>,
    limit: Option<i64>,
    writes: fn(&str) -> bool,
) -> Outcome {
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(refused(
            "InvalidInput",
            format!("home.log: `limit` is 1 to {MAX_LIMIT}"),
        ));
    }
    let limit = limit as usize;
    let pair = Pair {
        current: paths::calls_file(home),
        rotated: paths::calls_rotated(home),
    };
    let (start, filter) = match cursor {
        Some(text) => {
            let (place, carried) = filter.resume(text)?;
            (Some(place), carried)
        }
        None => (None, filter.clone()),
    };
    filter.check()?;
    let mut items = Vec::new();
    let mut bytes = 0usize;
    let mut skipped = 0i64;
    let mut last: Option<Cursor> = None;
    let mut more = false;
    let first = start.as_ref().map_or(0, |cursor| cursor.file);
    'files: for (index, path) in pair.files().into_iter().enumerate().skip(first) {
        #[cfg(unix)]
        let opened = File::open(path);
        #[cfg(windows)]
        let opened = windows::reader(path);
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if start.as_ref().is_some_and(|c| c.file == index) {
                    return Err(stale());
                }
                continue;
            }
            Err(error) => return Err(failed(error)),
        };
        let identity = Identity::of(&file).map_err(failed)?;
        let size = file.metadata().map_err(failed)?.len();
        let end = match &start {
            Some(cursor) if cursor.file == index => {
                if cursor.identity != identity || cursor.offset > size {
                    return Err(stale());
                }
                cursor.offset
            }
            _ => size,
        };
        let mut reader = Backward::new(&file, end);
        while let Some((offset, raw)) = reader.next_line().map_err(failed)? {
            let Some(line) = parse(&raw) else {
                skipped += 1;
                continue;
            };
            let row = row(&line);
            if !filter.matches(&line, &row, writes) {
                continue;
            }
            if items.len() == limit || bytes > PAGE_BYTES {
                more = true;
                break 'files;
            }
            bytes += raw.len();
            items.push(row);
            last = Some(Cursor {
                file: index,
                offset,
                identity,
            });
        }
    }
    let next = match (more, last) {
        (true, Some(last)) => SdkValue::Text(filter.cursor(&last)),
        _ => SdkValue::Null,
    };
    Ok(SdkValue::map([
        ("items", SdkValue::List(items)),
        ("next_cursor", next),
        ("skipped", SdkValue::Int(skipped)),
    ]))
}

fn stale() -> SdkRefusal {
    refused(
        "InvalidInput",
        "home.log: the cursor is stale (the call log was rotated or cleared); read from the start",
    )
}

/// One whole line as its JSON map; anything else is a torn or foreign line.
fn parse(bytes: &[u8]) -> Option<SdkValue> {
    let text = std::str::from_utf8(bytes).ok()?;
    match json::parse(text).ok()? {
        line @ SdkValue::Map(_) => Some(line),
        _ => None,
    }
}
