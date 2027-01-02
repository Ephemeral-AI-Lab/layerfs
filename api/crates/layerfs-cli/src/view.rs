//! The readable form of the calls whose answer reads better its own way:
//! `workspace exec` as the command's own output, `file blame` as one row
//! per range, `commit diff --with patch` as changed lines, and the next
//! page or window as the command line that reads it. Every other answer
//! takes [`crate::output::readable`].
use crate::output;
use layerfs_api::{Call, Kind};
use layerfs_protocol::sdk::SdkValue;
use std::io::{self, Write};

/// Prints `value`, the answer of `call` given as `words`, readably: the
/// call's own view, else the generic one; then, on stderr, the command
/// line of the next page (`next_cursor`), line window (`next_line`) or
/// byte window (`next_byte_offset`).
pub fn show(
    call: &Call,
    words: &[String],
    value: &SdkValue,
    patch: bool,
    from_head: bool,
) -> io::Result<()> {
    let printed = match call.name().as_str() {
        "file.read" if value.get_text("text").is_some() => numbered(value),
        "file.grep" => grep(value),
        "file.edit" | "file.apply" => changes(value, call),
        "file.blame" => blame(value),
        "commit.diff" if patch => diff(value, scoped(words)),
        "commit.list"
            if from_head && items(value).is_empty() && value.get_text("forked_from").is_some() =>
        {
            since_fork(value)
        }
        _ => output::readable(&without(value, "next_cursor"), call.form),
    };
    output::write_stdout(&empty_page(printed, value))?;
    if call.name() == "file.read" && value.get_bool("line_truncated") {
        output::diagnostic("layerfs: a line exceeded 48 KiB and was clipped");
    }
    let next = |key: &str, flag: &str| {
        let at = match value.get(key)? {
            SdkValue::Text(text) => text.clone(),
            SdkValue::Int(n) => n.to_string(),
            _ => return None,
        };
        let (mut drop, mut add) = (vec![flag], Vec::new());
        if flag == "--line" && call.name() == "file.read" {
            drop.extend(["--at", "--offset", "--offset-proof"]);
            if let Some(commit) = value.get_text("commit") {
                add.extend(["--at".to_owned(), quote(commit)]);
            }
            if let Some((offset, proof)) = value
                .get_int("next_offset")
                .zip(value.get_text("next_offset_proof"))
            {
                add.extend(["--offset".to_owned(), offset.to_string()]);
                add.extend(["--offset-proof".to_owned(), quote(proof)]);
            }
        }
        add.extend([flag.to_owned(), quote(&at)]);
        // nothing LayerFS gives for a next page holds a control character
        if add.iter().any(|word| word.contains(char::is_control)) {
            return None;
        }
        let line = again(call, words, &drop, &add);
        Some(format!("more: {}", output::command(&line)))
    };
    if let Some(line) = next("next_cursor", "--cursor")
        .or_else(|| next("next_line", "--line"))
        .or_else(|| next("next_byte_offset", "--byte-offset"))
    {
        output::diagnostic(&line);
    }
    Ok(())
}

/// `value` of `call` as [`show`] may print it ([`output::printable`]): a
/// file's own text is left as it is, as `cat` leaves it.
pub fn printable(call: &Call, mut value: SdkValue) -> SdkValue {
    let list = match call.name().as_str() {
        "file.read" => None,
        "file.grep" => Some("items"),
        "file.edit" | "file.apply" => Some("changed_lines"),
        _ if call.family == "file" => return output::printable(value, &[]),
        _ => return output::printable(value, output::LINES),
    };
    let kept: Vec<SdkValue> = (texts(&mut value, list).into_iter())
        .map(|text| std::mem::replace(text, SdkValue::text("")))
        .collect();
    let mut value = output::printable(value, &[]);
    for (place, text) in texts(&mut value, list).into_iter().zip(kept) {
        *place = text;
    }
    value
}

/// The `text` of `value`, or of each row of its `list`.
fn texts<'v>(value: &'v mut SdkValue, list: Option<&str>) -> Vec<&'v mut SdkValue> {
    fn field<'v>(value: &'v mut SdkValue, name: &str) -> Option<&'v mut SdkValue> {
        match value {
            SdkValue::Map(fields) => (fields.iter_mut())
                .find(|(key, _)| key == name)
                .map(|(_, value)| value),
            _ => None,
        }
    }
    fn text(value: &mut SdkValue) -> Option<&mut SdkValue> {
        field(value, "text").filter(|text| matches!(text, SdkValue::Text(_)))
    }
    let Some(list) = list else {
        return text(value).into_iter().collect();
    };
    match field(value, list) {
        Some(SdkValue::List(rows)) => (rows.iter_mut()).filter_map(text).collect(),
        _ => Vec::new(),
    }
}

/// `printed`, the readable form of any paged `value`, saying `(none on
/// this page)` rather than `(none)` when a next page follows (#1146).
pub fn empty_page(printed: String, value: &SdkValue) -> String {
    match value.get_text("next_cursor") {
        Some(_) if printed == "(none)\n" => "(none on this page)\n".to_owned(),
        _ => printed,
    }
}

/// An unfiltered empty list names the fork. The Branch's head can have
/// advanced to a newer publication without adding a Commit.
pub fn since_fork(value: &SdkValue) -> String {
    let fork = output::one_line(value.get_text("forked_from").unwrap_or_default());
    format!(
        "(none: no Commits since the Branch was forked at {fork}. \
         `commit list <project> <source-branch>` lists the source history)\n"
    )
}

/// Show the head followed by the numbered lines of each applied operation:
/// the first [`SHOWN`](layerfs_home::reply::values::SHOWN), then how many
/// more (`--json` lists every line the answer holds).
fn changes(value: &SdkValue, call: &Call) -> String {
    use std::fmt::Write as _;
    let mut summary = without(&without(value, "changed_lines"), "changed_lines_omitted");
    if let SdkValue::Map(fields) = &mut summary {
        fields.retain(|(key, _)| key != "commit");
    }
    let commit = value.get_text("commit").unwrap_or("-");
    let mut out = format!("commit  {commit}\n");
    if matches!(&summary, SdkValue::Map(fields) if !fields.is_empty()) {
        out.push_str(&output::readable(&summary, call.form));
    }
    if let Some(SdkValue::List(rows)) = value.get("changed_lines") {
        let shown = layerfs_home::reply::values::SHOWN;
        for row in rows.iter().take(shown) {
            let path = row.get_text("path").unwrap_or_default();
            let line = row.get_int("line").unwrap_or(0);
            let op = row.get_text("op").unwrap_or_default();
            let text = row.get_text("text").unwrap_or_default();
            let edit = row.get_int("edit").unwrap_or(0);
            let _ = writeln!(out, "{path}:{line}:{op} {text} (edit {edit})");
        }
        if rows.len() > shown {
            let more = rows.len() - shown;
            let _ = writeln!(out, "... and {more} more changed lines (--json lists them)");
        }
    }
    if value.get_bool("changed_lines_omitted") {
        out.push_str("Some changed lines did not fit in the answer.\n");
    }
    out
}

/// One readable grep record per match, context line, or file summary.
fn grep(value: &SdkValue) -> String {
    use std::fmt::Write as _;
    let rows = items(value);
    if rows.is_empty() {
        return "0 matches\n".to_owned();
    }
    let mut out = String::new();
    for row in rows {
        let path = row.get_text("path").unwrap_or_default();
        if let Some(line) = row.get_int("line") {
            let sep = if row.get_bool("context") { '-' } else { ':' };
            let text = row.get_text("text").unwrap_or_default();
            let suffix = if row.get_bool("line_truncated") {
                " [line clipped]"
            } else {
                ""
            };
            let _ = writeln!(out, "{path}{sep}{line}{sep}{text}{suffix}");
        } else if let Some(count) = row.get_int("count") {
            let _ = writeln!(out, "{path}:{count}");
        } else {
            let _ = writeln!(out, "{path}");
        }
    }
    out
}

/// A read window, numbered from its actual first line.
fn numbered(value: &SdkValue) -> String {
    use std::fmt::Write as _;
    let start = value.get_int("start_line").unwrap_or(1);
    let mut out = String::new();
    for (index, line) in value
        .get_text("text")
        .unwrap_or_default()
        .lines()
        .enumerate()
    {
        let _ = writeln!(out, "{:>6}\t{line}", start + index as i64);
    }
    out
}

/// `value` without its field `key`.
fn without(value: &SdkValue, key: &str) -> SdkValue {
    match value {
        SdkValue::Map(fields) => {
            SdkValue::Map((fields.iter()).filter(|(k, _)| k != key).cloned().collect())
        }
        other => other.clone(),
    }
}

fn items(value: &SdkValue) -> &[SdkValue] {
    match value.get("items") {
        Some(SdkValue::List(items)) => items,
        _ => &[],
    }
}

/// Whether `call` reads option `name` (written with `_`) from a file via
/// `--<name>-from`, matching [`crate::parse`].
fn takes_from(call: &Call, name: &str) -> bool {
    matches!(call.arg(name), Some(a) if a.optional && a.kind == Kind::Text)
}

/// The command line given, quoted for a shell, without the options `drop`
/// and their values, including underscore spellings and `-from` file forms.
/// Insert `add` before the option terminator or at the end. For `file`,
/// `--` marks only the next word, so drop it when no word follows.
fn again(call: &Call, words: &[String], drop: &[&str], add: &[String]) -> String {
    let named = |word: &str| {
        let Some(name) = word.strip_prefix("--") else {
            return false;
        };
        let flag = name.replace('_', "-");
        let in_drop = |opt: &str| drop.iter().any(|d| d.strip_prefix("--") == Some(opt));
        if in_drop(&flag) {
            return true;
        }
        flag.strip_suffix("-from")
            .is_some_and(|base| in_drop(base) && takes_from(call, &base.replace('-', "_")))
    };
    let mut line = vec![
        "layerfs".to_owned(),
        call.family.to_owned(),
        call.call.replace('_', "-"),
    ];
    let (mut skip, mut expect_value, mut literal, mut rest) = (false, false, false, false);
    for (idx, word) in words.iter().enumerate() {
        if std::mem::take(&mut skip) {
            continue;
        }
        if std::mem::take(&mut expect_value) || rest || std::mem::take(&mut literal) {
            line.push(quote(word));
        } else if word == "--" {
            if call.family != "file" {
                rest = true;
                line.extend_from_slice(add);
                line.push(word.clone());
            } else if idx + 1 < words.len() {
                literal = true;
                line.push(word.clone());
            }
        } else if named(word) {
            skip = true;
        } else if !word.split_once('=').is_some_and(|(word, _)| named(word)) {
            line.push(quote(word));
            if takes_value(call, word, words.get(idx + 1).map(String::as_str)) {
                expect_value = true;
            }
        }
    }
    if !rest {
        line.extend_from_slice(add);
    }
    line.join(" ")
}

/// Whether an option `word` without an inline `=` consumes the next word as
/// its value, matching [`crate::parse`].
fn takes_value(call: &Call, word: &str, next: Option<&str>) -> bool {
    if word.starts_with("--") && word.contains('=') {
        return false;
    }
    if call.family == "file" && call.call == "grep" && matches!(word, "-A" | "-B" | "-C") {
        return true;
    }
    match word {
        "--caller" | "--with" | "--scope" | "--scope-branch" | "--scope-project" | "-m" => {
            return true;
        }
        "--fail-on" if crate::parse::is_doctor(call) => return true,
        "--from"
            if call
                .args
                .iter()
                .any(|a| matches!(a.kind, Kind::Content | Kind::Json)) =>
        {
            return true;
        }
        "--patch" if call.family == "file" && call.call == "apply" => {
            return next.is_some_and(|w| w == "-" || !w.starts_with('-'));
        }
        "-h" | "--help" | "--text" | "--json" | "--detail" | "--progress" => return false,
        _ => {}
    }
    if call.options.iter().any(|a| a.shell == Some(word)) {
        return false;
    }
    let Some(name) = word.strip_prefix("--") else {
        return false;
    };
    let name = name.replace('-', "_");
    if name
        .strip_suffix("_from")
        .is_some_and(|base| takes_from(call, base))
    {
        return true;
    }
    call.options
        .iter()
        .find(|a| a.name == name)
        .is_some_and(|a| {
            a.shell.is_none() && !matches!(a.kind, Kind::Bool | Kind::Content | Kind::Function)
        })
}

/// `word` as one shell word: as it is when it is plain, else in single
/// quotes.
pub use layerfs_home::reply::outcome::shell_word as quote;

/// `file blame`: one row per range of lines, with its Commit and message.
fn blame(value: &SdkValue) -> String {
    let empty = Vec::new();
    let list = |key: &str| match value.get(key) {
        Some(SdkValue::List(rows)) => rows,
        _ => &empty,
    };
    let message = |commit: &str| {
        (list("commits").iter())
            .find(|c| c.get_text("commit") == Some(commit))
            .and_then(|c| c.get_text("message"))
            .unwrap_or("")
            .to_owned()
    };
    let rows: Vec<SdkValue> = (list("ranges").iter())
        .map(|range| {
            let (start, end) = (range.get_int("start"), range.get_int("end"));
            let lines = match (start, end) {
                (Some(start), Some(end)) if start != end => format!("{start}-{end}"),
                (Some(start), _) => start.to_string(),
                _ => "-".to_owned(),
            };
            let commit = range.get_text("commit").unwrap_or("");
            SdkValue::map([
                ("lines", SdkValue::text(lines)),
                ("commit", SdkValue::text(commit)),
                ("message", SdkValue::text(message(commit))),
            ])
        })
        .collect();
    output::readable(&SdkValue::map([("items", SdkValue::List(rows))]), None)
}

/// Lines of context around each change in a `--with patch` hunk.
const CONTEXT: usize = 3;

/// One line of a file's difference: its operation (`' '`, `'-'` or `'+'`),
/// its text, and whether a newline ends it on its side.
type PatchLine<'a> = (char, &'a str, bool);

/// The answer's per-line difference as a unified diff: one hunk per group
/// of changes with [`CONTEXT`] lines around it, so `file apply --patch`
/// takes it back. The rows split the text on LF, as the Store compared it:
/// the last row of a side has no newline, and an empty last row is the
/// newline that ends the file.
fn diff(value: &SdkValue, scoped: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for item in items(value) {
        let path = item.get_text("path").unwrap_or_default();
        let Some(SdkValue::List(rows)) = item.get("hunks") else {
            output::diagnostic(&no_text_diff(item, path, scoped));
            continue;
        };
        if path.contains(['\t', '\r', '\n']) {
            output::diagnostic(&format!(
                "layerfs: cannot represent the path {path:?} in a patch"
            ));
            continue;
        }
        let rows: Vec<(char, &str)> = (rows.iter())
            .map(|row| {
                let op = match row.get_text("op") {
                    Some("-") => '-',
                    Some("+") => '+',
                    _ => ' ',
                };
                (op, row.get_text("text").unwrap_or(""))
            })
            .collect();
        let lines = patch_lines(&rows);
        let old_path = format!("a{path}");
        let new_path = format!("b{path}");
        let (from, to) = match item.get_text("change") {
            Some("added") => ("/dev/null", new_path.as_str()),
            Some("removed") => (old_path.as_str(), "/dev/null"),
            _ => (old_path.as_str(), new_path.as_str()),
        };
        let groups = groups(&lines);
        // a change of metadata only has no line to show; an added or removed
        // empty file has a single empty row and still needs a zero-line hunk
        // so `file apply --patch` recreates or removes it
        if groups.is_empty() {
            let empty_file = matches!(item.get_text("change"), Some("added" | "removed"))
                && rows.len() == 1
                && rows[0].1.is_empty();
            if empty_file {
                let _ = writeln!(out, "--- {from}\n+++ {to}\n@@ -0,0 +0,0 @@");
            }
            continue;
        }
        let _ = writeln!(out, "--- {from}\n+++ {to}");
        for (start, end) in groups {
            let before = |op: char| lines[..start].iter().filter(|l| l.0 != op).count();
            let count = |op: char| lines[start..end].iter().filter(|l| l.0 != op).count();
            let range = |op: char| {
                let (before, count) = (before(op), count(op));
                let first = if count == 0 { before } else { before + 1 };
                format!("{first},{count}")
            };
            let _ = writeln!(out, "@@ -{} +{} @@", range('+'), range('-'));
            for &(op, text, newline) in &lines[start..end] {
                out.push(op);
                out.push_str(text);
                out.push('\n');
                if !newline {
                    out.push_str("\\ No newline at end of file\n");
                }
            }
        }
    }
    out
}

/// Whether the command line narrowed the diff with `--path`.
fn scoped(words: &[String]) -> bool {
    (words.iter()).any(|word| word == "--path" || word.starts_with("--path="))
}

/// Why `item`, a listed change, shows no lines, and how to read them when
/// it has some: binary, past the 1 MiB a line diff compares, or left out
/// because the answer was full.
pub fn no_text_diff(item: &SdkValue, path: &str, scoped: bool) -> String {
    let path = output::one_line(path);
    let read = format!(
        "compare the two sides with `layerfs file read <project> <branch> {path} --at <commit>`, \
         the Commits `commit diff --detail` names as from and to"
    );
    let why = match (item.get_text("no_text"), item.get_bool("hunks_omitted")) {
        (Some("binary"), _) => "a binary file (not UTF-8 text, or it holds a NUL byte)".to_owned(),
        (Some("too_large"), _) => {
            format!("a side is larger than 1 MiB, the most a line diff compares; {read}")
        }
        (_, true) if scoped => {
            format!("its lines do not fit one answer (128 KiB with --path); {read}")
        }
        (_, true) => format!(
            "its lines did not fit this answer beside the other files; \
             read them alone with `--path {path}`"
        ),
        _ => "no lines changed (a folder, a link, or only its mode or time changed)".to_owned(),
    };
    format!("layerfs: no text diff for {path}: {why}")
}

/// The rows as patch lines: each side's last row ends without a newline,
/// and is left out when empty (the file ended with one). A line both sides
/// share whose newline differs is shown removed, then added.
fn patch_lines<'a>(rows: &[(char, &'a str)]) -> Vec<PatchLine<'a>> {
    let left_last = rows.iter().rposition(|row| row.0 != '+');
    let right_last = rows.iter().rposition(|row| row.0 != '-');
    let mut lines = Vec::with_capacity(rows.len());
    for (at, &(op, text)) in rows.iter().enumerate() {
        let on_left = op != '+';
        let on_right = op != '-';
        let left_end = on_left && Some(at) == left_last;
        let right_end = on_right && Some(at) == right_last;
        // the empty last row of a side is the newline that ends that side
        let left = on_left && !(left_end && text.is_empty());
        let right = on_right && !(right_end && text.is_empty());
        match (left, right) {
            (true, true) if left_end == right_end => lines.push((' ', text, !left_end)),
            (true, true) => {
                lines.push(('-', text, !left_end));
                lines.push(('+', text, !right_end));
            }
            (true, false) => lines.push(('-', text, !left_end)),
            (false, true) => lines.push(('+', text, !right_end)),
            (false, false) => {}
        }
    }
    lines
}

/// The `[start, end)` ranges of `lines` each hunk shows: every changed
/// line with up to [`CONTEXT`] unchanged lines on each side, two groups
/// joined when their context would meet.
fn groups(lines: &[PatchLine<'_>]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        if line.0 == ' ' {
            continue;
        }
        let start = at.saturating_sub(CONTEXT);
        let end = (at + 1 + CONTEXT).min(lines.len());
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

/// `workspace exec`: the command's stdout and stderr
/// written as they are to this process's own, then on stderr what else
/// the answer says (a cancel, a spilled output file).
pub fn exec(value: &SdkValue) -> io::Result<()> {
    let write = |key: &str, out: &mut dyn Write| {
        match value.get(key) {
            Some(SdkValue::Text(text)) => out.write_all(text.as_bytes()),
            Some(SdkValue::Bytes(bytes)) => out.write_all(bytes),
            _ => Ok(()),
        }?;
        out.flush()
    };
    let stdout = write("stdout", &mut io::stdout().lock());
    let _ = write("stderr", &mut io::stderr().lock());
    if value.get("cancelled") == Some(&SdkValue::Bool(true)) {
        output::diagnostic("layerfs: the command was cancelled");
    }
    if value.get("output_held") == Some(&SdkValue::Bool(true)) {
        output::diagnostic(
            "layerfs: a descendant still held stdout or stderr after the command exited; \
             pipes closed (redirect background output to a file to avoid SIGPIPE)",
        );
    }
    for (key, which) in [("stdout_file", "stdout"), ("stderr_file", "stderr")] {
        if let Some(file) = value.get_text(key) {
            output::diagnostic(&cut_note(which, file));
        }
    }
    stdout
}

/// Where the whole of a command's output is when its answer holds the end.
pub fn cut_note(which: &str, file: &str) -> String {
    let file = output::one_line(file);
    format!("layerfs: its {which} was cut to the last 1 MiB; all of it is in {file}")
}
