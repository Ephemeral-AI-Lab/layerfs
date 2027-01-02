//! A call prints its readable answer on stdout, or one JSON line with
//! `--json`. A refusal goes to stderr in the same form, with exit 125 (130 when `Stopped`;
//! 3 when a second signal ends the process before the answer is written in full).
use crate::run::{REFUSED, STOPPED};
use layerfs_api::{json, Form, NodeKind, Part, Status};
use layerfs_home::log::tail::escaped;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::{self, Write};
use std::process::ExitCode;

/// `value` as its readable form may print it: every control character of a
/// text or a key but those of `kept` is written as its escape (`\u{1b}`).
/// Answers hold text of other machines and names of files, and none of it
/// may steer the terminal.
pub fn printable(value: SdkValue, kept: &[char]) -> SdkValue {
    match value {
        SdkValue::Text(text) => SdkValue::Text(shown(text, kept)),
        SdkValue::List(items) => {
            SdkValue::List(items.into_iter().map(|i| printable(i, kept)).collect())
        }
        SdkValue::Map(fields) => {
            let fields = fields.into_iter();
            SdkValue::Map(
                fields
                    .map(|(key, value)| (shown(key, &[]), printable(value, kept)))
                    .collect(),
            )
        }
        other => other,
    }
}

fn shown(text: String, kept: &[char]) -> String {
    match text.contains(char::is_control) {
        true => escaped(text.as_bytes(), kept),
        false => text,
    }
}

/// `line`, a command to run, or why it is not shown: with a control
/// character written as its escape it would be another command.
pub fn command(line: &str) -> &str {
    match line.contains(|c: char| c.is_control() && !LINES.contains(&c)) {
        true => "(not shown: it holds a control character; `--json` has what it is made of)",
        false => line,
    }
}

/// What the readable form keeps of a text with several lines.
pub const LINES: &[char] = &['\n', '\t'];

/// `value` as one line of JSON that a terminal shows as it is: JSON itself
/// lets DEL and the control characters above it through.
pub fn json_line(value: &SdkValue) -> String {
    let printed = json::print(value);
    if !printed.contains(char::is_control) {
        return printed;
    }
    let mut line = String::with_capacity(printed.len() + 8);
    for c in printed.chars() {
        match c.is_control() {
            true => line.push_str(&format!("\\u{:04x}", u32::from(c))),
            false => line.push(c),
        }
    }
    line
}

/// Prints `refusal` on stderr: one line of JSON, `{"error","message"}`,
/// `fix` when there is one and the fields the next call needs; with
/// `detail` (`--detail`) its long form, which adds `detail` (for `Stopped`,
/// `{ phase, committed, where }`). With `text`
/// it reads as `error: <message>  (<code>)`, then the fix and the fields.
pub fn refusal(refusal: &SdkRefusal, detail: bool, text: bool) -> ExitCode {
    diagnostic(&refusal_line(refusal, detail, text));
    let code = match layerfs_home::reply::outcome::public_code(&refusal.code) {
        "Stopped" => STOPPED,
        _ => REFUSED,
    };
    ExitCode::from(code)
}

/// [`refusal`]'s text, without its line end.
pub fn refusal_line(refusal: &SdkRefusal, detail: bool, text: bool) -> String {
    let value = layerfs_api::refusal::value(refusal, detail);
    match text {
        true => refusal_text(&value).trim_end().to_owned(),
        false => json_line(&value),
    }
}

/// A refusal's readable form: its message and code, then `fix:` and each
/// other field it carries, indented; a message's next lines are indented
/// further, so that none reads as one of these.
pub fn refusal_text(value: &SdkValue) -> String {
    let fix = value.get_text("fix").map(command);
    let value = &printable(value.clone(), LINES);
    let code = value.get_text("error").unwrap_or("Refused");
    let message = value.get_text("message").unwrap_or("");
    let message = message.replace('\n', "\n      ");
    let mut text = format!("error: {message}  ({code})\n");
    if let Some(fix) = fix {
        text.push_str(&format!("  fix: {fix}\n"));
    }
    if let SdkValue::Map(fields) = value {
        let shown = ["error", "message", "fix"];
        for (key, field) in fields.iter().filter(|(k, _)| !shown.contains(&k.as_str())) {
            let news = !matches!(field, SdkValue::Null | SdkValue::Bool(false));
            if news {
                let said = one_line(&inline(key, field));
                text.push_str(&format!("  {}: {said}\n", label(key)));
            }
        }
    }
    text
}

/// Prints a call's result; `form` is the call's declared answer, which
/// the readable form reads for the columns its rows may leave out.
pub fn result(value: &SdkValue, text: bool, form: Option<&Form>) -> ExitCode {
    stdout_status(write_result(value, text, form))
}

pub(crate) fn write_result(value: &SdkValue, text: bool, form: Option<&Form>) -> io::Result<()> {
    let printed = if text {
        readable(value, form)
    } else {
        format!("{}\n", json_line(value))
    };
    write_stdout(&printed)
}

/// A doctor's answer in the readable form (`--text`, layerfs-project#227
/// §3.2), from its long form: one line per node that is not `ok` (its id,
/// status, check and message, then its fix), in the answer's order, then
/// the counts. A node that is `not_checked` says what blocked it or why.
pub fn doctor(answer: &SdkValue) -> ExitCode {
    print(&doctor_text(answer))
}

/// Formats the verification report as lines for a terminal.
pub fn verify_text(answer: &SdkValue) -> String {
    use std::fmt::Write as _;
    let target = answer
        .get_text("project")
        .or_else(|| answer.get_text("store"))
        .unwrap_or("");
    let mut text = format!(
        "{target}  {}  {}\n",
        answer.get_text("engine").unwrap_or(""),
        answer.get_text("status").unwrap_or("")
    );
    if let Some(SdkValue::List(layers)) = answer.get("layers") {
        for layer in layers {
            let _ = write!(
                text,
                "  {}  {}",
                layer.get_text("layer").unwrap_or(""),
                layer.get_text("status").unwrap_or("")
            );
            if let Some(reason) = layer.get_text("reason") {
                let _ = write!(text, " ({reason})");
            }
            text.push('\n');
        }
    }
    if let Some(SdkValue::List(problems)) = answer.get("problems") {
        for problem in problems {
            let _ = writeln!(
                text,
                "  {}  {}",
                problem.get_text("check").unwrap_or(""),
                problem.get_text("message").unwrap_or("")
            );
        }
    }
    if let Some(scanned) = answer.get("scanned") {
        let _ = writeln!(
            text,
            "Scanned {} objects, {} trees, {} heads. {} problems.",
            scanned.get_int("objects").unwrap_or(0),
            scanned.get_int("trees").unwrap_or(0),
            scanned.get_int("heads").unwrap_or(0),
            answer.get_int("problems_count").unwrap_or(0)
        );
    }
    text
}

/// Formats a doctor's long answer in the readable form (`--text`): one
/// line per node that is not `ok`, worst first, with its id, status, check,
/// message and fix; then the count of nodes per status.
pub fn doctor_text(answer: &SdkValue) -> String {
    let mut nodes = Vec::new();
    doctor_nodes(answer, &mut nodes);
    let mut counts: Vec<(Status, usize)> = Status::WORST_FIRST.iter().map(|s| (*s, 0)).collect();
    let mut rows: Vec<[String; 3]> = Vec::new();
    for node in &nodes {
        for list in unlisted_kinds(node) {
            let status = Status::NotChecked;
            if let Some((_, count)) = counts.iter_mut().find(|(held, _)| *held == status) {
                *count += 1;
            }
            rows.push([
                node_id(node),
                status.word().to_owned(),
                format!("{list} were not listed"),
            ]);
        }
        let status = node_status(node).unwrap_or(Status::Ok);
        if let Some((_, count)) = counts.iter_mut().find(|(held, _)| *held == status) {
            *count += 1;
        }
        if status == Status::Ok {
            continue;
        }
        let said = match status {
            Status::NotChecked => unchecked(node),
            _ => {
                let check = node.get_text("check").unwrap_or("");
                let message = node.get_text("message").unwrap_or("");
                match fix_of(node) {
                    Some(fix) => format!("{check}: {message}  fix: {fix}"),
                    None => format!("{check}: {message}"),
                }
            }
        };
        rows.push([node_id(node), status.word().to_owned(), said]);
    }
    // worst first (`doctor.worst_first`), the walk's order within a status
    let rank =
        |row: &[String; 3]| (Status::WORST_FIRST.iter()).position(|status| status.word() == row[1]);
    rows.sort_by_key(rank);
    let mut printed = String::new();
    if rows.is_empty() {
        printed.push_str("ok: every node is ok\n");
    }
    let width = |at: usize| rows.iter().map(|row| row[at].chars().count()).max();
    let (id_width, status_width) = (width(0).unwrap_or(0), width(1).unwrap_or(0));
    for [id, status, said] in &rows {
        printed.push_str(&format!(
            "{id:<id_width$}  {status:<status_width$}  {said}\n"
        ));
    }
    let counted: Vec<String> = (counts.iter())
        .filter(|(_, count)| *count > 0)
        .map(|(status, count)| format!("{count} {}", status.word()))
        .collect();
    printed.push_str(&crate::style::bold(&format!(
        "counts: {}",
        counted.join(", ")
    )));
    printed.push('\n');
    printed
}

/// Every node of a doctor's answer, the root first, then each list of
/// nodes under it (keyed by its kind's list word) in order.
fn doctor_nodes<'a>(node: &'a SdkValue, out: &mut Vec<&'a SdkValue>) {
    let SdkValue::Map(fields) = node else { return };
    out.push(node);
    for (key, value) in fields {
        let listed = NodeKind::ALL.iter().any(|kind| kind.list() == key);
        if let (true, SdkValue::List(children)) = (listed, value) {
            for child in children {
                doctor_nodes(child, out);
            }
        }
    }
}

fn unlisted_kinds(node: &SdkValue) -> impl Iterator<Item = &'static str> + '_ {
    NodeKind::ALL
        .into_iter()
        .map(NodeKind::list)
        .filter(|list| node.get(&format!("{list}_not_listed")) == Some(&SdkValue::Bool(true)))
}

/// A node's own status, when it says one.
fn node_status(node: &SdkValue) -> Option<Status> {
    node.get_text("status").and_then(Status::named)
}

/// A node's id: its `id`, else `<kind>:<name>` from the kind word that
/// names it (the home is `home`).
fn node_id(node: &SdkValue) -> String {
    if let Some(id) = node.get_text("id") {
        return id.to_owned();
    }
    let named = NodeKind::ALL.iter().find_map(|kind| {
        let name = node.get(kind.word())?;
        Some(match kind {
            NodeKind::Home => "home".to_owned(),
            kind => format!("{}:{}", kind.word(), name_of(name)),
        })
    });
    named.unwrap_or_default()
}

/// What a `not_checked` node says: what blocked it, or why it has no
/// verdict.
fn unchecked(node: &SdkValue) -> String {
    let check = node
        .get_text("check")
        .map_or(String::new(), |check| format!("{check}: "));
    match (node.get("blocked_by"), node.get_text("reason")) {
        (Some(by @ SdkValue::Map(fields)), _) => {
            let named = (fields.iter())
                .find(|(key, _)| key != "status")
                .map_or(String::new(), |(kind, name)| {
                    format!("{kind}:{}", name_of(name))
                });
            match by.get_text("status") {
                Some(status) => format!("{check}blocked by {named} ({status})"),
                None => format!("{check}blocked by {named}"),
            }
        }
        (_, Some(reason)) => format!("{check}{reason}"),
        _ => check.trim_end_matches(": ").to_owned(),
    }
}

/// A node's fix as one shell line: its `fix`, else its remedy's steps'
/// words, each step quoted for the shell and joined by `&&`.
fn fix_of(node: &SdkValue) -> Option<String> {
    if let Some(fix) = node.get_text("fix") {
        return Some(fix.to_owned());
    }
    let Some(SdkValue::List(steps)) = node.get("remedy").and_then(|remedy| remedy.get("steps"))
    else {
        return None;
    };
    let lines: Option<Vec<String>> = (steps.iter())
        .map(|step| match step.get("argv") {
            Some(SdkValue::List(words)) => {
                let words: Option<Vec<String>> = words
                    .iter()
                    .map(|word| match word {
                        SdkValue::Text(word) => Some(quoted(word)),
                        _ => None,
                    })
                    .collect();
                words.map(|words| words.join(" "))
            }
            _ => None,
        })
        .collect();
    lines
        .filter(|lines| !lines.is_empty())
        .map(|lines| lines.join(" && "))
}

/// One shell word, single-quoted when it holds anything but plain
/// characters.
use layerfs_home::reply::outcome::shell_word as quoted;

/// The worst status a doctor's answer holds, in either form: each node's
/// own status and rollup (a short form holds only the nodes that are not
/// `ok`); `ok` when it says none. `--fail-on` compares it.
pub fn doctor_status(answer: &SdkValue) -> Status {
    let mut nodes = Vec::new();
    doctor_nodes(answer, &mut nodes);
    let mut worst = Status::Ok;
    for node in nodes {
        if unlisted_kinds(node).next().is_some() {
            worst = worst.worse(Status::NotChecked);
        }
        let rollup = node
            .get("rollup")
            .and_then(|rollup| rollup.get_text("status"));
        for status in node_status(node)
            .into_iter()
            .chain(rollup.and_then(Status::named))
        {
            worst = worst.worse(status);
        }
    }
    worst
}

fn name_of(value: &SdkValue) -> String {
    match value {
        SdkValue::Text(text) => text.clone(),
        other => json::print(other),
    }
}

/// Writes one line to stderr, its control characters as [`printable`]
/// writes them. A stderr that is gone loses it and the exit
/// code stays the outcome's own (`eprintln!` would panic).
pub fn diagnostic(line: &str) {
    let line = escaped(line.as_bytes(), LINES);
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// Writes `printed` to stdout.
pub fn print(printed: &str) -> ExitCode {
    stdout_status(write_stdout(printed))
}

pub(crate) fn write_stdout(printed: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(printed.as_bytes())?;
    out.flush()
}

fn stdout_status(result: io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(REFUSED),
    }
}

/// Report a local output failure after the call's result is known.
pub(crate) fn completed(
    result: io::Result<()>,
    text: bool,
    command: Option<i64>,
    fail: bool,
) -> ExitCode {
    if let Err(error) = &result {
        let message = format!("the LayerFS call succeeded, but writing stdout failed: {error}");
        if text {
            let exit = command.map_or_else(String::new, |code| format!(" (command exit {code})"));
            diagnostic(&format!("layerfs: {message}{exit}"));
        } else {
            let value = SdkValue::map([
                ("error", SdkValue::text("Failed")),
                ("message", SdkValue::text(message)),
                ("outcome", SdkValue::text("ok")),
                ("exit_code", command.map_or(SdkValue::Null, SdkValue::Int)),
            ]);
            diagnostic(&json_line(&value));
        }
    }
    // The workspace command's status remains authoritative in every form.
    command.map_or_else(
        || match fail && result.is_ok() {
            true => ExitCode::from(1),
            false => stdout_status(result),
        },
        |code| ExitCode::from(u8::try_from(code).unwrap_or(1)),
    )
}

/// Fields shown as human sizes, beside every `*_bytes`.
const SIZE_FIELDS: &[&str] = &["size", "bytes"];

/// Whether field `key` holds a byte count.
fn is_size(key: &str) -> bool {
    SIZE_FIELDS.contains(&key) || key.ends_with("_bytes")
}

/// The progress phases whose `done` and `total` are bytes: a Store, a
/// project's parts or an image sent to a machine (`send`), a Store move's
/// `snapshot` and `verify` (each hashes the file), a Store compaction's
/// `build`, a backup's `hash`, `upload` and `download`, and the bytes
/// `project.export` wrote (`export` and its last event `finalize`; an
/// image copy's `export` carries no counts). Every other phase with counts
/// counts steps or things: a doctor's, a create's, a start's, a remove's.
const BYTE_PHASES: [&str; 9] = [
    "send", "snapshot", "verify", "hash", "upload", "download", "export", "finalize", "build",
];

/// One progress event as the terminal line shows it, `elapsed` seconds
/// after its phase's first ([`PhaseClock`]): `done`/`total` in bytes (with a rate) only in a phase
/// that moves bytes, else as plain counts (a doctor's or a create's steps;
/// conformance R4 F8). A byte phase with a known `total` above 0 adds the
/// share done, `floor(100 × done / total)` capped at 100, and, once the
/// rate is measured over at least 1 s with `done` above 0, the time left at
/// that rate: `phase: send  120 MiB/512 MiB  23%  (40 MiB/s, ~10s left)`.
pub fn progress_line(phase: &str, done: Option<i64>, total: Option<i64>, elapsed: f64) -> String {
    let bytes = BYTE_PHASES.contains(&phase);
    let shown = |n: i64| match bytes {
        true => format_size(n),
        false => n.to_string(),
    };
    let mut status = format!("phase: {}", escaped(phase.as_bytes(), &[]));
    if let Some(done) = done {
        status.push_str(&format!("  {}", shown(done)));
        if let Some(total) = total {
            status.push_str(&format!("/{}", shown(total)));
        }
        let known = total.filter(|&total| bytes && total > 0);
        if let Some(total) = known {
            let share = (i128::from(done.max(0)) * 100 / i128::from(total)).min(100);
            status.push_str(&format!("  {share}%"));
        }
        if bytes && elapsed > 0.5 && done > 0 {
            let rate = (done as f64) / elapsed;
            let left = match known {
                Some(total) if elapsed >= 1.0 => {
                    let seconds = (total.saturating_sub(done).max(0) as f64 / rate).ceil();
                    format!(", ~{} left", time_left(seconds as u64))
                }
                _ => String::new(),
            };
            status.push_str(&format!("  ({}/s{left})", format_size(rate as i64)));
        }
    }
    status
}

/// Where the progress line's rate is measured from: the first event of
/// the phase it is shown for. Each phase counts its own `done` from 0, so a
/// call with several byte phases (`store.move`, `backup.create`) starts the
/// clock again at each phase change; the time spent in earlier phases would
/// otherwise lower the rate and raise the time left.
#[derive(Debug, Default)]
pub struct PhaseClock {
    phase: String,
    start: Option<std::time::Instant>,
}

impl PhaseClock {
    /// Seconds from the first event of `phase` (in a row) to `now`.
    pub fn elapsed(&mut self, phase: &str, now: std::time::Instant) -> f64 {
        match self.start {
            Some(start) if self.phase == phase => (now - start).as_secs_f64(),
            _ => {
                self.phase.clear();
                self.phase.push_str(phase);
                self.start = Some(now);
                0.0
            }
        }
    }
}

/// A time left as the progress line shows it: `~Ns` under a minute, `~Nm`
/// under an hour, else `~NhMm` (whole minutes and hours, rounded down).
fn time_left(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        _ => format!("{}h{}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// Formats byte counts as human units (B, KiB, MiB, GiB, TiB, PiB).
pub fn format_size(bytes: i64) -> String {
    if bytes < 0 {
        return bytes.to_string();
    }
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut val = bytes as f64;
    for (i, unit) in units.iter().enumerate() {
        val /= 1024.0;
        if val < 1024.0 || i == units.len() - 1 {
            let mut s = format!("{val:.1}");
            if s.ends_with(".0") {
                s.truncate(s.len() - 2);
            }
            return format!("{s} {unit}");
        }
    }
    format!("{bytes} B")
}

/// One scalar as the readable form shows it: a byte count as a size, a
/// Commit id by its first 14 characters (a prefix every lookup takes).
pub fn format_field(key: &str, value: &SdkValue) -> String {
    match value {
        SdkValue::Int(n) if is_size(key) => format_size(*n),
        SdkValue::Text(text) if is_node(text) => text[..SHORT_ID].to_owned(),
        _ => cell(value),
    }
}

/// The characters a Commit id shows: its tag and six bytes.
const SHORT_ID: usize = 14;

/// Whether `text` is a Commit or publication id: 66 hex characters.
fn is_node(text: &str) -> bool {
    text.len() == 66 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// One scalar as a table cell.
fn cell(value: &SdkValue) -> String {
    match value {
        SdkValue::Null => "-".to_owned(),
        SdkValue::Text(text) => text.clone(),
        SdkValue::Int(n) => n.to_string(),
        SdkValue::Bool(b) => b.to_string(),
        other => json::print(other),
    }
}

/// `text` on one line, a line break as its escape.
pub fn one_line(text: &str) -> String {
    text.replace('\n', "\\n")
}

/// A value on one line: a scalar as [`format_field`], a list joined by
/// commas (a record by its first value: a change by its path), anything
/// else as JSON.
fn inline(key: &str, value: &SdkValue) -> String {
    let first = |item: &SdkValue| match item {
        SdkValue::Map(fields) => fields.first().map(|(k, v)| format_field(k, v)),
        other => Some(format_field(key, other)),
    };
    match value {
        SdkValue::List(items) => {
            let items: Vec<String> = items.iter().filter_map(first).collect();
            items.join(", ")
        }
        other => format_field(key, other),
    }
}

fn scalar(value: &SdkValue) -> bool {
    !matches!(value, SdkValue::Map(_) | SdkValue::List(_))
}

/// A key as a label: `memory_used_bytes` reads `memory used` (its value
/// shows as a size), `file_count` reads `file count`.
fn label(key: &str) -> String {
    let key = match key.strip_suffix("_bytes") {
        // `fix` is LayerFS's own line
        Some(base) if !base.is_empty() && base != "fix" => base,
        _ => key,
    };
    key.replace('_', " ")
}

/// The readable form: a file's text as it is; `done` for a result that
/// says only that it worked; otherwise each scalar as an aligned `label
/// value` line, each map as an indented block under its label, each list
/// of records as a table (a list other than `items` under its label) and
/// each list of plain values one per line. `form`, the call's declared
/// answer, gives each list's row form.
pub fn readable(value: &SdkValue, form: Option<&Form>) -> String {
    if let Some(SdkValue::Text(text)) = value.get("text") {
        return text.clone();
    }
    let SdkValue::Map(fields) = value else {
        return format!("{}\n", cell(value));
    };
    let only_ok = matches!(&fields[..], [(key, SdkValue::Bool(true))] if key == "ok");
    if fields.is_empty() || only_ok {
        return "done\n".to_owned();
    }
    let mut out = String::new();
    block(fields, form, 0, &mut out);
    out
}

/// The fields of one map at `indent`, as [`readable`] lays them out.
fn block(fields: &[(String, SdkValue)], form: Option<&Form>, indent: usize, out: &mut String) {
    let pad = " ".repeat(indent);
    let width = (fields.iter())
        .filter(|(_, v)| scalar(v) || matches!(v, SdkValue::List(l) if l.iter().all(scalar)))
        .map(|(k, _)| label(k).chars().count())
        .max()
        .unwrap_or(0);
    for (name, field) in fields {
        match field {
            SdkValue::List(rows) if !rows.is_empty() && rows.iter().all(|r| !scalar(r)) => {
                let declared = match form.and_then(|form| form.part(name)) {
                    Some(Part::Rows(rows)) => Some(*rows),
                    _ => None,
                };
                if !out.is_empty() {
                    out.push('\n');
                }
                if name != "items" {
                    out.push_str(&format!("{pad}{}\n", crate::style::bold(&label(name))));
                }
                out.push_str(&table(rows, declared, &pad));
            }
            SdkValue::List(items) if name == "items" && indent == 0 => match items.is_empty() {
                true => out.push_str("(none)\n"),
                false => {
                    for item in items {
                        out.push_str(&format!("{}\n", one_line(&format_field(name, item))));
                    }
                }
            },
            SdkValue::Map(inner) => {
                out.push_str(&format!("{pad}{}\n", label(name)));
                let declared = match form.and_then(|form| form.part(name)) {
                    Some(Part::Rows(rows)) => Some(*rows),
                    _ => None,
                };
                block(inner, declared, indent + 2, out);
            }
            other => {
                let shown = match other {
                    SdkValue::List(items) if items.is_empty() => "(none)".to_owned(),
                    other => inline(name, other),
                };
                // a text's next lines stay in the values' column
                let shown = shown.replace('\n', &format!("\n{pad}{:<width$}  ", ""));
                out.push_str(&format!("{pad}{:<width$}  {shown}\n", label(name)));
            }
        }
    }
}

/// What a `*_not_listed` flag says under a table.
fn note(flag: &str) -> String {
    match flag {
        "workspaces_not_listed" => {
            "Workspaces kept on the machine (`layerfs workspace list` reads them)".to_owned()
        }
        other => format!("{} here", label(other)),
    }
}

/// The cell of column `column` in a row that left it out. The short form
/// leaves out `state: ready` (and null, false and empty values), so a row
/// with no `state` is `ready`; any other absent value is `-`.
fn absent(column: &str) -> &'static str {
    match column {
        "state" => "ready",
        _ => "-",
    }
}

/// The fields a row says beside its table, not in a column: its fix and
/// its message, one line each under the table.
const BESIDE: [&str; 2] = ["fix", "message"];

/// A row's STATE cell: its state (`ready` when left out), with its
/// `reason` (`broken: outdated`) and what it is blocked by (`blocked by
/// machine docker (outdated)`).
fn state(row: &SdkValue) -> String {
    let mut cell = row.get_text("state").unwrap_or(absent("state")).to_owned();
    if let Some(SdkValue::Map(by)) = row.get("blocked_by") {
        if let Some((word, name)) = by.first() {
            cell.push_str(&format!(" by {word} {}", self::cell(name)));
        }
        if let Some(reason) = row.get("blocked_by").and_then(|by| by.get_text("reason")) {
            cell.push_str(&format!(" ({reason})"));
        }
    }
    if let Some(reason) = row.get_text("reason") {
        cell.push_str(&format!(": {reason}"));
    }
    cell
}

/// Rows as aligned columns under bold headers, each line after `pad`;
/// nested values are left out. A row form (`declared`) whose rows carry a
/// state keeps its STATE column when every row left `state: ready` out, in
/// the place its long form gives it; the STATE cell carries the row's
/// reason and what blocks it ([`state`]). A row's fix and message are
/// lines under the table, named by the row's first cell; a message cut
/// short (`message_truncated`) ends in `…` and takes no column. A `*_not_listed`
/// flag is no column: a note under the table names the rows it is set on.
fn table(rows: &[SdkValue], declared: Option<&Form>, pad: &str) -> String {
    let mut columns: Vec<&str> = Vec::new();
    let mut flags: Vec<&str> = Vec::new();
    for row in rows {
        if let SdkValue::Map(fields) = row {
            for (key, value) in fields {
                if key.ends_with("_not_listed") {
                    if !flags.contains(&key.as_str()) {
                        flags.push(key);
                    }
                } else if scalar(value)
                    && !BESIDE.contains(&key.as_str())
                    && key != "message_truncated"
                    && !columns.contains(&key.as_str())
                {
                    columns.push(key);
                }
            }
        }
    }
    let long = declared.map_or(&[][..], |form| form.long);
    if let Some(at) = long.iter().position(|key| *key == "state") {
        if !columns.is_empty() && !columns.contains(&"state") {
            let before = |key: &&str| long.iter().position(|k| k == key).is_some_and(|i| i < at);
            let place = columns.iter().take_while(|key| before(key)).count();
            columns.insert(place, "state");
        }
    }
    // the STATE cell says the reason; a row blocked by something says so
    // there too, so a STATE column stands for both
    let blocked = rows.iter().any(|row| row.get("blocked_by").is_some());
    if blocked && !columns.contains(&"state") {
        columns.push("state");
    }
    if columns.contains(&"state") {
        columns.retain(|column| *column != "reason");
    }
    if columns.is_empty() {
        return format!("{pad}(none)\n");
    }
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            columns
                .iter()
                .map(|c| match *c {
                    "state" => state(row),
                    c => (row.get(c))
                        .map(|v| format_field(c, v))
                        .unwrap_or_else(|| absent(c).to_owned()),
                })
                .map(|cell| one_line(&cell))
                .collect()
        })
        .collect();
    let headers: Vec<String> = columns.iter().map(|c| label(c).to_uppercase()).collect();
    let widths: Vec<usize> = (headers.iter().enumerate())
        .map(|(i, header)| {
            (cells.iter().map(|r| r[i].chars().count()))
                .max()
                .unwrap_or(0)
                .max(header.chars().count())
        })
        .collect();
    let line = |values: &[String]| {
        let text = (values.iter().zip(&widths))
            .map(|(v, w)| format!("{v:<w$}"))
            .collect::<Vec<_>>()
            .join("  ");
        format!("{pad}{}", text.trim_end())
    };
    let mut out = format!("{}\n", crate::style::bold(&line(&headers)));
    for row in &cells {
        out.push_str(&format!("{}\n", line(row)));
    }
    let beside: Vec<(String, String)> = (rows.iter().zip(&cells))
        .flat_map(|(row, cells)| {
            BESIDE.iter().filter_map(move |key| {
                let mut said = match *key {
                    "message" => one_line(row.get_text(key)?),
                    _ => row.get_text(key)?.to_owned(),
                };
                if *key == "message" && row.get("message_truncated") == Some(&SdkValue::Bool(true))
                {
                    said.push_str(" …");
                }
                let named = match *key {
                    "fix" => format!("fix {}:", cells[0]),
                    _ => format!("{}:", cells[0]),
                };
                Some((named, said))
            })
        })
        .collect();
    if !beside.is_empty() {
        out.push('\n');
        let width = beside
            .iter()
            .map(|(n, _)| n.chars().count())
            .max()
            .unwrap_or(0);
        for (named, said) in &beside {
            out.push_str(&format!("{pad}{named:<width$} {said}\n"));
        }
    }
    for flag in flags {
        let named: Vec<String> = (rows.iter().zip(&cells))
            .filter(|(row, _)| row.get(flag) == Some(&SdkValue::Bool(true)))
            .map(|(_, cells)| cells[0].clone())
            .collect();
        if !named.is_empty() {
            out.push_str(&format!("{pad}{}: {}\n", note(flag), named.join(", ")));
        }
    }
    out
}
