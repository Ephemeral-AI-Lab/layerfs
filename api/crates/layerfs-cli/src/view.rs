//! The readable form of the calls whose answer reads better its own way:
//! `workspace exec` as the command's own output, `file blame` as one row
//! per range, `commit diff --with patch` as changed lines, and the next
//! page or window as the command line that reads it. Every other answer
//! takes [`crate::output::readable`].
use crate::output;
use layerfs_api::Call;
use layerfs_protocol::sdk::SdkValue;
use std::io::{self, Write};

/// Prints `value`, the answer of `call` given as `words`, readably: the
/// call's own view, else the generic one; then, on stderr, the command
/// line of the next page (`next_cursor`) or line window (`next_line`).
pub fn show(call: &Call, words: &[String], value: &SdkValue, patch: bool) -> io::Result<()> {
    let printed = match call.name().as_str() {
        "file.read" if value.get_text("text").is_some() => numbered(value),
        "file.grep" => grep(value),
        "file.edit" | "file.apply" => changes(value, call),
        "file.blame" => blame(value),
        "commit.diff" if patch => diff(value),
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
        let mut command = if flag == "--line" && call.name() == "file.read" {
            let mut command = again(call, words, &[flag, "--at", "--offset", "--offset-proof"]);
            if let Some(commit) = value.get_text("commit") {
                command.push_str(&format!(" --at {}", quote(commit)));
            }
            if let Some((offset, proof)) = value
                .get_int("next_offset")
                .zip(value.get_text("next_offset_proof"))
            {
                command.push_str(&format!(" --offset {offset}"));
                command.push_str(&format!(" --offset-proof {}", quote(proof)));
            }
            command
        } else {
            again(call, words, &[flag])
        };
        command.push_str(&format!(" {flag} {}", quote(&at)));
        Some(format!("more: {command}"))
    };
    if let Some(line) = next("next_cursor", "--cursor").or_else(|| next("next_line", "--line")) {
        output::diagnostic(&line);
    }
    Ok(())
}

/// `printed`, the readable form of any paged `value`, saying `(none on
/// this page)` rather than `(none)` when a next page follows (#1146).
pub fn empty_page(printed: String, value: &SdkValue) -> String {
    match value.get_text("next_cursor") {
        Some(_) if printed == "(none)\n" => "(none on this page)\n".to_owned(),
        _ => printed,
    }
}

/// Show the head followed by the numbered lines of each applied operation.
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
        for row in rows {
            let path = row.get_text("path").unwrap_or_default();
            let line = row.get_int("line").unwrap_or(0);
            let op = row.get_text("op").unwrap_or_default();
            let text = row.get_text("text").unwrap_or_default();
            let edit = row.get_int("edit").unwrap_or(0);
            let _ = writeln!(out, "{path}:{line}:{op} {text} (edit {edit})");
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

/// The command line given, without `flag` and its value, quoted for a
/// shell: what reads the next page with `flag` added.
fn again(call: &Call, words: &[String], flags: &[&str]) -> String {
    let mut line = vec![
        "layerfs".to_owned(),
        call.family.to_owned(),
        call.call.replace('_', "-"),
    ];
    let mut skip = false;
    let mut literal = false;
    for word in words {
        if std::mem::take(&mut skip) {
            continue;
        }
        if std::mem::take(&mut literal) {
            line.push(quote(word));
        } else if word == "--" {
            line.push(word.clone());
            literal = true;
        } else if flags.iter().any(|flag| word == flag) {
            skip = true;
        } else if !word
            .split_once('=')
            .is_some_and(|(word, _)| flags.contains(&word))
        {
            line.push(quote(word));
        }
    }
    line.join(" ")
}

/// `word` as one shell word: as it is when it is plain, else in single
/// quotes.
fn quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:@%+=,".contains(c);
    match !word.is_empty() && word.chars().all(plain) {
        true => word.to_owned(),
        false => format!("'{}'", word.replace('\'', r"'\''")),
    }
}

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

/// Rebuild both text sides from the structured hunk rows. Their JSON form
/// splits on LF and includes a final empty entry for a trailing newline.
fn diff(value: &SdkValue) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for item in items(value) {
        let path = item.get_text("path").unwrap_or_default();
        let Some(SdkValue::List(hunks)) = item.get("hunks") else {
            output::diagnostic(&format!("layerfs: no text diff for {path}"));
            continue;
        };
        if path.contains(['\t', '\r', '\n']) {
            output::diagnostic(&format!(
                "layerfs: cannot represent the path {path:?} in a patch"
            ));
            continue;
        }
        let side = |skip| {
            hunks
                .iter()
                .filter(|line| line.get_text("op") != Some(skip))
                .filter_map(|line| line.get_text("text"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let old = side("+");
        let new = side("-");
        let left: Vec<_> = old.split_inclusive('\n').collect();
        let right: Vec<_> = new.split_inclusive('\n').collect();
        let old_path = format!("a{path}");
        let new_path = format!("b{path}");
        let (from, to) = match item.get_text("change") {
            Some("added") => ("/dev/null", new_path.as_str()),
            Some("removed") => (old_path.as_str(), "/dev/null"),
            _ => (old_path.as_str(), new_path.as_str()),
        };
        let range = |size| {
            if size == 0 {
                "0,0".to_owned()
            } else {
                format!("1,{size}")
            }
        };
        let _ = writeln!(
            out,
            "--- {from}\n+++ {to}\n@@ -{} +{} @@",
            range(left.len()),
            range(right.len())
        );
        let prefix = left.iter().zip(&right).take_while(|(a, b)| a == b).count();
        let suffix = left[prefix..]
            .iter()
            .rev()
            .zip(right[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let mut emit = |op: char, lines: &[&str]| {
            for line in lines {
                out.push(op);
                out.push_str(line);
                if !line.ends_with('\n') {
                    out.push_str("\n\\ No newline at end of file\n");
                }
            }
        };
        emit(' ', &left[..prefix]);
        emit('-', &left[prefix..left.len() - suffix]);
        emit('+', &right[prefix..right.len() - suffix]);
        emit(' ', &left[left.len() - suffix..]);
    }
    out
}

/// `workspace exec` without `--stream`: the command's stdout and stderr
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
            output::diagnostic(&format!("layerfs: the rest of its {which} is in {file}"));
        }
    }
    stdout
}
