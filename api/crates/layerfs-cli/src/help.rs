//! `layerfs help [family [call]]`, from the call table and the words beside
//! it ([`layerfs_api::guide`]): the concepts, a first session and the
//! families; one family's calls; one call's arguments, options, answer and
//! example.
use crate::output;
use crate::style::bold;
use layerfs_api::{guide, Arg, Call, Kind};
use std::process::ExitCode;

fn shell(name: &str) -> String {
    name.replace('_', "-")
}

/// The families under the headings the top help groups them in.
#[cfg(windows)]
const GROUPS: [(&str, &[&str]); 2] = [
    ("Native Windows NFS", &["workspace"]),
    ("Set up and inspect", &["home"]),
];
#[cfg(unix)]
const GROUPS: [(&str, &[&str]); 3] = [
    (
        "Files and history",
        &["project", "branch", "commit", "file"],
    ),
    ("Run commands", &["sandbox", "workspace"]),
    (
        "Set up and look after",
        &["home", "machine", "store", "backup"],
    ),
];

#[cfg(unix)]
const CONCEPTS: &[&str] = &[
    "Project     files with history, kept in a Store; written <store>/<project>",
    "Branch      a line of Commits; main moves only by `branch publish`",
    "Commit      a saved tree; its id, or a prefix of 8 or more characters",
    "Sandbox     an isolated place to run commands; `host` is this host itself",
    "Workspace   a Branch mounted in a Sandbox; written <sandbox>:<name>",
    "Machine     where Stores and Sandboxes live: macos-host or linux-host, docker, lima, apple-container",
    "Store       the database that holds projects: sqlite or postgresql",
];

#[cfg(unix)]
const START: &[&str] = &[
    "layerfs home init",
    "layerfs store create shop",
    "layerfs project init shop/web ~/code/web",
    "layerfs branch fork shop/web work",
    "echo hi | layerfs file write shop/web work /hello.txt -m \"say hi\"",
    "layerfs branch publish shop/web work",
    "layerfs sandbox create box",
    "layerfs workspace mount shop/web work --sandbox box",
    "layerfs workspace exec box:work \"npm test\"",
    "layerfs workspace commit box:work -m \"tests pass\"",
];

#[cfg(windows)]
const CONCEPTS: &[&str] = &[
    "Home        records and call history under the selected LayerFS root",
    "Windows     experimental native Client for NFS integration",
    "Workspace   a host:<id> on a controller-provisioned Windows daemon",
    "Controller  sends a private envelope on stdin and captures the private result",
];
#[cfg(windows)]
const START: &[&str] = &[
    "layerfs home get --caller example",
    "layerfs home init --caller example",
    "layerfs help workspace mount",
];

const OPTIONS: &[&str] = &[
    "--caller NAME    who makes the call, recorded with its Commits; else LAYERFS_CALLER; required",
    "--text, --json   readable text (default); pass --json for one line of JSON",
    "--detail         every key of the result, and a refusal's detail ({ phase, committed, where } for Stopped)",
    #[cfg(unix)]
    "--with a,b       add the sections a call lists",
    "-h, --help       help for a family or a call",
];

/// `file apply`'s two input forms, each with a short example.
const APPLY_INPUT: &[&str] = &[
    "a unified diff, with --patch: --- a/<path> and +++ b/<path> headers (or /<path>),",
    "--- /dev/null to add a file, +++ /dev/null to delete one:",
    "    --- a/src/app.js",
    "    +++ b/src/app.js",
    "    @@ -1 +1 @@",
    "    -const port = 80;",
    "    +const port = 8080;",
    "a JSON list of changes, without --patch: applied in order; each an op and its call's fields",
    "(ops write, edit, mkdir, chmod, rm, cp, mv):",
    r#"    [{"op":"edit","path":"/src/app.js","old_string":"80","new_string":"8080"},"#,
    r#"     {"op":"write","path":"/README.md","content":"port 8080\n"}]"#,
];

/// One call's usage line.
pub fn usage(call: &Call) -> String {
    let mut line = format!("layerfs {} {}", call.family, shell(call.call));
    for arg in call.args {
        if matches!(arg.kind, Kind::Content | Kind::Json) {
            continue;
        }
        // as the rows write them: `<name>`, and `[name]` when optional
        let word = match arg.optional {
            true if call.family == "file" && call.call == "grep" && arg.name == "path" => {
                "[path ...]".to_owned()
            }
            false if call.family == "file" && call.call == "glob" && arg.name == "pattern" => {
                "<pattern> [pattern ...]".to_owned()
            }
            true => format!("[{}]", shell(arg.name)),
            false => format!("<{}>", shell(arg.name)),
        };
        line.push(' ');
        line.push_str(&word);
    }
    for arg in call.options {
        if let Some(word) = option_word(call, arg) {
            match (arg.required, arg.repeat) {
                (true, true) => line.push_str(&format!(" {word} ...")),
                (true, false) => line.push_str(&format!(" {word}")),
                (false, true) => line.push_str(&format!(" [{word}]...")),
                (false, false) => line.push_str(&format!(" [{word}]")),
            }
        }
    }
    if call.family == "file" && call.call == "apply" {
        line.push_str(
            " [--patch [<file>|-]] [--from <file>] \
             (stdin by default: a JSON list, or a unified diff with the patch option)",
        );
    } else if piped(call) {
        line.push_str(" [--from <file>] (content from stdin)");
    }
    if !call.with.is_empty() {
        let sections: Vec<&str> = call.with.iter().map(|section| section.name).collect();
        line.push_str(&format!(" [--with {}]", sections.join(",")));
    }
    // the doctor's own switch, not a call option
    if crate::parse::is_doctor(call) {
        line.push_str(&format!(" [--fail-on {}]", crate::parse::fail_on_words()));
    }
    line
}

/// Whether the call reads a positional from stdin or `--from`.
fn piped(call: &Call) -> bool {
    (call.args.iter()).any(|a| matches!(a.kind, Kind::Content | Kind::Json))
}

/// One option as the shell writes it: a value word as the call's row shows
/// it ([`crate::words`]); a Commit message by its short flag, `-m msg`;
/// none for SDK-only options such as command sinks and cancellation.
fn option_word(call: &Call, arg: &Arg) -> Option<String> {
    Some(match (arg.shell, arg.name, arg.kind) {
        (Some(flag), _, _) => flag.to_owned(),
        (_, "on_progress", _) => "--progress".to_owned(),
        (_, _, Kind::Function) => return None,
        (_, "message", Kind::Text) => "-m msg".to_owned(),
        (_, "after_context", Kind::Int) => "-A N".to_owned(),
        (_, "before_context", Kind::Int) => "-B N".to_owned(),
        (_, "context", Kind::Int) if call.family == "file" && call.call == "grep" => {
            "-C N".to_owned()
        }
        (_, "ignore_case", Kind::Bool) if call.family == "file" && call.call == "grep" => {
            "-i".to_owned()
        }
        (_, "paths", Kind::Json) if call.family == "file" && call.call == "grep" => return None,
        (_, "patterns", Kind::Json) if call.family == "file" && call.call == "glob" => return None,
        (_, name, Kind::Bool | Kind::Content) => format!("--{}", shell(name)),
        (_, name, Kind::Json) if arg.repeat => format!("--{} K=V", shell(name)),
        (_, name, _) => format!(
            "--{} {}",
            shell(name),
            crate::usage_words::word(&call.name(), name)
        ),
    })
}

/// Prints help for `topic`: nothing, a family, or a family and a call.
pub fn print(topic: &[&str]) -> ExitCode {
    match topic {
        ["--json"] => crate::discovery::help(),
        [] => output::print(&top()),
        [family] => match family_help(family) {
            Some(text) => output::print(&text),
            None => unknown(topic),
        },
        [family, name] => {
            match layerfs_api::calls()
                .into_iter()
                .find(|c| c.family == *family && shell(c.call) == shell(name))
            {
                Some(call) => output::print(&call_help(call)),
                None => unknown(topic),
            }
        }
        _ => unknown(topic),
    }
}

/// The top help: what LayerFS is, its concepts, a first session, the
/// families by heading, the options of every call and the exit codes.
fn top() -> String {
    let mut text = format!(
        "{}\n\nUsage: layerfs <family> <call> <arguments> [options]\n\n",
        bold(&format!(
            "layerfs {}: a versioned filesystem for AI agents",
            env!("CARGO_PKG_VERSION")
        ))
    );
    text.push_str(&format!("{}\n{}\n", bold("Concepts"), indented(CONCEPTS)));
    text.push_str(&format!("{}\n{}\n", bold("Get started"), indented(START)));
    let families = layerfs_api::families();
    let listed = |name: &str| GROUPS.iter().any(|(_, names)| names.contains(&name));
    let others: Vec<&str> = (families.iter().map(|f| f.name))
        .filter(|name| !listed(name))
        .collect();
    let groups = GROUPS.iter().copied().chain([("Other", &others[..])]);
    let groups = groups.filter(|(_, names)| families.iter().any(|f| names.contains(&f.name)));
    for (at, (heading, names)) in groups.enumerate() {
        // a blank line between groups
        if at > 0 {
            text.push('\n');
        }
        text.push_str(&format!("{}\n", bold(heading)));
        for family in families.iter().filter(|f| names.contains(&f.name)) {
            let calls: Vec<String> = family.calls().iter().map(|c| shell(c.call)).collect();
            text.push_str(&format!("  {:<10} {}\n", family.name, calls.join(", ")));
        }
    }
    text.push_str(&format!(
        "\n{}\n{}\n",
        bold("Options on every call"),
        indented(OPTIONS)
    ));
    #[cfg(unix)]
    text.push_str(&format!(
        "Doctors: --fail-on {} exits 1 when the answer's rollup reaches that status\n",
        crate::parse::fail_on_words()
    ));
    #[cfg(windows)]
    text.push_str("Exit codes are 0 for success, 2 for invalid arguments and 125 for a refusal.\n");
    #[cfg(unix)]
    text.push_str(
        "Exit 0 done · 1 a doctor's rollup reached its --fail-on status · 2 wrong command line · \
         3 outcome unknown (a second signal ended it before its answer; inspect before acting) · \
         125 refused · 130 stopped (Stopped; --detail adds { phase, committed, where }), with the reason on stderr\n",
    );
    text.push_str(
        "Root: LAYERFS_ROOT, else ~/.layerfs; its home is <root>/home · More: layerfs help <family> [<call>]\n",
    );
    text
}

/// Lines, each indented by two spaces.
fn indented(lines: &[&str]) -> String {
    let mut text = String::new();
    for line in lines {
        text.push_str("  ");
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// One family's help: its line, then each call with its one-line help.
fn family_help(family: &str) -> Option<String> {
    let family = (layerfs_api::families().iter()).find(|f| f.name == family)?;
    let calls = family.calls();
    let mut text = format!(
        "{}: {}\n\n",
        bold(family.name),
        guide::family(family.name).unwrap_or("")
    );
    let width = calls.iter().map(|c| c.call.len()).max().unwrap_or(0);
    for call in calls.iter() {
        text.push_str(&format!("  {:<width$}  {}\n", shell(call.call), call.help));
    }
    text.push_str(&format!(
        "\n`layerfs help {} <call>` shows its arguments, options and an example.\n",
        family.name
    ));
    Some(text)
}

/// Rows of a word and its meaning, the words in one column.
fn rows(rows: &[(String, String)]) -> String {
    let width = rows
        .iter()
        .map(|(w, _)| w.chars().count())
        .max()
        .unwrap_or(0);
    let mut text = String::new();
    for (word, means) in rows {
        text.push_str(&format!("  {word:<width$}  {means}\n"));
    }
    text
}

/// One call's help: its usage line, what it does, its arguments and
/// options with their meanings, what it answers, and an example.
pub fn call_help(call: &Call) -> String {
    let name = call.name();
    let means = |arg: &str| guide::arg(&name, arg).unwrap_or("").to_owned();
    let mut text = format!("{}\n\n{}.\n", bold(&usage(call)), sentence(call.help));
    let args: Vec<(String, String)> = (call.args.iter())
        .filter(|a| a.kind != Kind::Function)
        .map(|a| (format!("<{}>", shell(a.name)), means(a.name)))
        .collect();
    if !args.is_empty() {
        text.push_str(&format!("\n{}\n{}", bold("Arguments"), rows(&args)));
    }
    if call.family == "file" && call.call == "apply" {
        text.push_str(&format!("\n{}\n", bold("Input")));
        for line in APPLY_INPUT {
            text.push_str(&format!("  {line}\n"));
        }
    }
    let mut options: Vec<(String, String)> = (call.options.iter())
        .filter_map(|a| Some((option_word(call, a)?, means(a.name))))
        .collect();
    if call.family == "file" && call.call == "apply" {
        let patch =
            "the input is a unified diff, not a JSON list: from this file, or stdin with - or no file"
                .to_owned();
        options.push(("--patch [<file>|-]".to_owned(), patch));
    }
    if call.family == "file" && call.call == "grep" {
        let numbered =
            "accepted and changes nothing: every match answers its line number".to_owned();
        options.push(("-n".to_owned(), numbered));
    }
    if piped(call) {
        let from = "read the content from this file instead of stdin".to_owned();
        options.push(("--from <file>".to_owned(), from));
    }
    if crate::parse::is_doctor(call) {
        options.push((
            "--fail-on <when>".to_owned(),
            "exit 1 when the answer's rollup reaches this status: never (the default), \
             error, warning (or worse) or not_checked (or worse)"
                .to_owned(),
        ));
    }
    if !options.is_empty() {
        text.push_str(&format!("\n{}\n{}", bold("Options"), rows(&options)));
    }
    if let Some(form) = call.form {
        let mut answer = form.always.join(", ");
        if !form.sometimes.is_empty() {
            let more = form.sometimes.join(", ");
            answer = match answer.is_empty() {
                true => format!("{more}, when they apply"),
                false => format!("{answer}; also {more} when they apply"),
            };
        }
        let short: Vec<&str> = form.always.iter().chain(form.sometimes).copied().collect();
        let extra: Vec<&str> = (form.long.iter().copied())
            .filter(|key| !short.contains(key))
            .collect();
        text.push_str(&format!("\n{}\n  {answer}\n", bold("Answers")));
        if !extra.is_empty() {
            text.push_str(&format!("  --detail adds: {}\n", extra.join(", ")));
        }
    }
    if let Some(example) = guide::example(&name) {
        text.push_str(&format!("\n{}\n  {example}\n", bold("Example")));
    }
    text
}

/// `text` with its first letter upper-case.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn unknown(topic: &[&str]) -> ExitCode {
    output::diagnostic(&format!(
        "layerfs: no help for `{}`; `layerfs help` lists the families",
        topic.join(" ")
    ));
    ExitCode::from(crate::run::USAGE)
}
