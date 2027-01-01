//! The requests of the `file` family's calls, one per call: its
//! positionals and options, snake_case, as the call table names them;
//! and the values they carry.
use layerfs_protocol::sdk::SdkValue;

/// `file.read(project, branch, path, { at, line, limit, offset, offset_proof })`.
#[derive(Clone, Debug, Default)]
pub struct FileRead {
    /// The project, `<store>/<project>`.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The Commit read instead of the Branch's head: an id or a prefix.
    pub at: Option<String>,
    /// The file.
    pub path: String,
    /// The first line, 1-based.
    pub line: Option<i64>,
    /// The most lines, 1 to 2000.
    pub limit: Option<i64>,
    /// Byte offset matching `line` at a pinned Commit (from a prior `next_offset`).
    pub offset: Option<i64>,
    /// The Store's proof for a positive offset, from a prior `next_offset_proof`.
    pub offset_proof: Option<String>,
}

/// `file.stat(project, branch, path, { at })`.
#[derive(Clone, Debug, Default)]
pub struct FileStat {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The Commit read instead of the Branch's head.
    pub at: Option<String>,
    /// The path.
    pub path: String,
}

/// `file.list(project, branch, path, { at, limit, cursor })`.
#[derive(Clone, Debug, Default)]
pub struct FileList {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The Commit read instead of the Branch's head.
    pub at: Option<String>,
    /// The folder.
    pub path: String,
    /// The most rows in one page.
    pub limit: Option<i64>,
    /// The `next_cursor` of the page before.
    pub cursor: Option<String>,
}

/// `file.glob(project, branch, pattern, path, { exclude, at, limit,
/// cursor })` and `file.grep(project, branch, pattern, path, { include,
/// exclude, ignore_case, at, limit, cursor })`.
#[derive(Clone, Debug, Default)]
pub struct FileSearch {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The glob or grep expression.
    pub pattern: String,
    /// More globs beside `pattern` (`file.glob`): a path matches when any
    /// of them does.
    pub patterns: Vec<String>,
    /// The folder searched; `/` when absent.
    pub path: Option<String>,
    /// Only paths this glob matches (`file.grep`).
    pub include: Option<String>,
    /// No path this glob matches.
    pub exclude: Option<String>,
    /// Letters of either case match (`file.grep`).
    pub ignore_case: bool,
    /// Additional roots for grep.
    pub paths: Vec<String>,
    /// Match literal text instead of regular expressions.
    pub fixed: bool,
    /// Context lines before a match.
    pub before: Option<i64>,
    /// Context lines after a match.
    pub after: Option<i64>,
    /// Return one row per matching file.
    pub files_only: bool,
    /// Return one count per matching file.
    pub count: bool,
    /// The Commit read instead of the Branch's head.
    pub at: Option<String>,
    /// The most rows in one page.
    pub limit: Option<i64>,
    /// The `next_cursor` of the page before.
    pub cursor: Option<String>,
}

/// `file.glob`'s request.
pub type FileGlob = FileSearch;
/// `file.grep`'s request.
pub type FileGrep = FileSearch;

/// `file.history(project, branch, path, { at, traversal, limit, cursor })`.
#[derive(Clone, Debug, Default)]
pub struct FileHistory {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The path, which may be absent at the head.
    pub path: String,
    /// The Commit the history starts at instead of the head.
    pub at: Option<String>,
    /// `provenance` or `branch`.
    pub traversal: Option<String>,
    /// The most rows in one page.
    pub limit: Option<i64>,
    /// The `next_cursor` of the page before.
    pub cursor: Option<String>,
}

/// `file.blame(project, branch, path, { at, line, limit })`.
#[derive(Clone, Debug, Default)]
pub struct FileBlame {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The Commit read instead of the Branch's head.
    pub at: Option<String>,
    /// The file.
    pub path: String,
    /// The first line, 1-based.
    pub line: Option<i64>,
    /// The most lines, 1 to 2000.
    pub limit: Option<i64>,
}

/// What every write takes besides its own arguments.
#[derive(Clone, Debug, Default)]
pub struct Guard {
    /// The head the Branch must be at: an id or a prefix.
    pub expected: Option<String>,
    /// A Commit of the Branch's history, an id or a prefix: the write is
    /// refused when a path it changes differs at the head from it.
    pub unchanged_since: Option<String>,
    /// The Commit message.
    pub message: Option<String>,
    /// Who makes the Commit (#1104).
    pub caller: Option<String>,
    /// The lowest-level ancestor the caller may create.
    pub parent_floor: Option<String>,
}

/// `file.write(project, branch, path, content, { mode, create, expected,
/// unchanged_since, message })`.
#[derive(Clone, Debug)]
pub struct FileWrite {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The file.
    pub path: String,
    /// What it holds.
    pub content: Content,
    /// Its permission bits in octal text, `0644`.
    pub mode: Option<String>,
    /// Refused when the path exists at the head.
    pub create: bool,
    /// The head guard and message.
    pub guard: Guard,
}

/// `file.edit(project, branch, path, { old_string, new_string,
/// replace_all, expected, message })`.
#[derive(Clone, Debug, Default)]
pub struct FileEdit {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The file.
    pub path: String,
    /// Old and new text pairs, applied in this order.
    pub edits: Vec<(String, String)>,
    /// Every occurrence instead of exactly one.
    pub replace_all: bool,
    /// The head guard and message.
    pub guard: Guard,
}

/// `file.rm(project, branch, path, { recursive, expected, message })`.
#[derive(Clone, Debug, Default)]
pub struct FileRm {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The path.
    pub path: String,
    /// A folder with everything in it.
    pub recursive: bool,
    /// The head guard and message.
    pub guard: Guard,
}

/// `file.mkdir(project, branch, path, { mode, expected, message })`.
#[derive(Clone, Debug, Default)]
pub struct FileMkdir {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The folder.
    pub path: String,
    /// Its permission bits in octal text, `0755`.
    pub mode: Option<String>,
    /// The head guard and message.
    pub guard: Guard,
}

/// `file.mv(project, branch, from, to, { expected, message })`.
#[derive(Clone, Debug, Default)]
pub struct FileMv {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The path moved.
    pub from: String,
    /// Where to.
    pub to: String,
    /// The head guard and message.
    pub guard: Guard,
}

/// `file.cp(project, branch, path, to, { from, overwrite, expected,
/// unchanged_since, message })`.
#[derive(Clone, Debug, Default)]
pub struct FileCp {
    /// The project.
    pub project: String,
    /// The Branch written.
    pub branch: String,
    /// The path copied.
    pub path: String,
    /// Where to.
    pub to: String,
    /// The Branch, `main` or Commit (an id or a prefix of 8 or more
    /// characters) `path` is copied as; the Branch's own head when absent.
    pub from: Option<String>,
    /// Replace what `to` holds instead of refusing `Exists`.
    pub overwrite: bool,
    /// The head guard and message.
    pub guard: Guard,
}

/// `file.apply(project, branch, changes, { expected, message })`.
#[derive(Clone, Debug, Default)]
pub struct FileApply {
    /// The project.
    pub project: String,
    /// The Branch.
    pub branch: String,
    /// The changes, in order.
    pub changes: Vec<Change>,
    /// The changes came from one unified diff, not an ordered operations list.
    pub unified_patch: bool,
    /// The head guard and message.
    pub guard: Guard,
}

/// One `file.*` Store method with its engine arguments (camelCase; an absent
/// value is not sent), as a file call built them.
#[derive(Clone, Debug)]
pub struct FileOp {
    /// The engine method.
    pub method: &'static str,
    /// Its arguments, without the project.
    pub args: Vec<(String, SdkValue)>,
}

/// File content: text or bytes.
#[derive(Clone, Debug)]
pub enum Content {
    /// Text.
    Text(String),
    /// Bytes.
    Bytes(Vec<u8>),
}

/// One change of `file.apply`: its fields as sent, in order (snake_case;
/// any value).
#[derive(Clone, Debug, Default)]
pub struct Change {
    /// Its fields.
    pub fields: Vec<(String, SdkValue)>,
}
