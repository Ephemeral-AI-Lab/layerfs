//! The command line of one call, read against its table entry (S §2.1,
//! §2.2): positionals in the table's order, then `--options`. A content or
//! JSON positional (`file write`'s content, `file apply`'s changes) is read
//! from stdin, or from `--from <file>`; a text option `--x` also takes
//! `--x-from <file>`. A secret option (`password`) is read from stdin when
//! its own flag is given (`--password-stdin`) and taken no other way.
//! Anything wrong here is exit 2, before any call.
use layerfs_api::{json, Arg, Call, FailOn, Kind};
use layerfs_protocol::sdk::SdkValue;
use std::io::Read;

/// A command line that is wrong; nothing is called.
pub struct Usage(pub String);

/// The front-end switches that are not call arguments.
#[derive(Default)]
pub struct Switches {
    /// `--json`: choose one line of JSON instead of the default text.
    pub json: bool,
    /// Help was requested in an option position.
    pub help: bool,
    /// `--progress`: progress as JSON lines on stderr.
    pub progress: bool,
    /// `--scope <folder>` with `--scope-project <store>/<project>` and
    /// `--scope-branch <name>` (O32).
    pub scope: Option<SdkValue>,
    /// `--detail`: the long form, of the result and of a refusal.
    pub detail: bool,
    /// `--fail-on` (`doctor` only): the rollup status that exits 1
    /// (`error`, `warning` or `not_checked`, each with what is worse), or
    /// none (`never`, the default: a report exits 0 whatever it found).
    pub fail_on: FailOn,
}

/// Whether `call` is a doctor: the calls `--fail-on` belongs to, as their
/// own switch rather than a call option. The one place the CLI decides it.
pub fn is_doctor(call: &Call) -> bool {
    call.call == "doctor"
}

/// The words `--fail-on` takes, as its usage line and refusal say them.
pub fn fail_on_words() -> String {
    let words: Vec<&str> = FailOn::ALL.iter().map(|when| when.word()).collect();
    words.join("|")
}

/// One parsed call: its named arguments and the switches.
pub struct Parsed {
    pub args: SdkValue,
    pub switches: Switches,
    /// A write's input left unread for the call's route to read
    /// (`file write`'s content, an unscoped `file apply`'s changes).
    pub input: Option<layerfs_api::CliInput>,
}

fn usage(message: impl Into<String>) -> Usage {
    Usage(message.into())
}

/// Whether the call reads this positional from stdin or `--from`.
fn piped(arg: &Arg) -> bool {
    matches!(arg.kind, Kind::Content | Kind::Json)
}

/// A shell word as the value an argument of `kind` takes.
fn value(call: &Call, arg: &Arg, word: &str) -> Result<SdkValue, Usage> {
    let what = || format!("{}: `{}`", call.name(), arg.name.replace('_', "-"));
    match arg.kind {
        Kind::Int => word
            .parse::<i64>()
            .map(SdkValue::Int)
            .map_err(|_| usage(format!("{} must be a whole number", what()))),
        Kind::Json => {
            json::parse(word).map_err(|why| usage(format!("{} is not JSON: {}", what(), why.0)))
        }
        Kind::Size => Ok(match word.parse::<i64>() {
            Ok(n) => SdkValue::Int(n),
            Err(_) => SdkValue::text(word),
        }),
        Kind::Bool => match word {
            "true" => Ok(SdkValue::Bool(true)),
            "false" => Ok(SdkValue::Bool(false)),
            _ => Err(usage(format!("{} is true or false", what()))),
        },
        _ => Ok(SdkValue::text(word)),
    }
}

/// `file glob <project> <branch> <pattern> [pattern ...] [path]`: takes
/// the globs after the first out of `positionals` (whose table line holds
/// `on_line` words, the folder last) and answers them. The last word is the
/// folder when it starts with `/` and holds no `*`, `?` or `[`; every
/// other word after the first pattern is one more pattern.
fn more_globs<'w>(positionals: &mut Vec<&'w str>, on_line: usize) -> Vec<&'w str> {
    // the words after project, branch and the first pattern
    let after = on_line.saturating_sub(1);
    if positionals.len() <= after {
        return Vec::new();
    }
    let mut more = positionals.split_off(after);
    let folder = |word: &&str| word.starts_with('/') && !word.contains(['*', '?', '[']);
    if more.last().is_some_and(folder) {
        positionals.extend(more.pop());
    }
    more
}

/// The refusal of a command line whose `given` positionals are more than
/// the call's `on_line` arguments. When the last argument is a command line
/// (`workspace exec`), its words were given unquoted: the refusal shows
/// them quoted as one.
fn too_many(call: &Call, on_line: &[&Arg], given: &[&str]) -> Usage {
    let extra = &given[on_line.len()..];
    let (many, verb) = match extra.len() {
        1 => ("one too many", "is"),
        _ => ("too many", "are"),
    };
    let mut message = format!(
        "{} {} takes {} argument{}; `{}` {verb} {many}",
        call.family,
        call.call.replace('_', "-"),
        on_line.len(),
        if on_line.len() == 1 { "" } else { "s" },
        extra.join(" ")
    );
    if on_line.last().is_some_and(|arg| arg.name == "command") {
        let line = given[on_line.len() - 1..].join(" ");
        message.push_str(&format!(
            "; quote the command line as one word: {}",
            crate::view::quote(&line)
        ));
    }
    usage(message)
}

/// Bytes as text when they are UTF-8, else as bytes.
fn content(bytes: Vec<u8>) -> SdkValue {
    match String::from_utf8(bytes) {
        Ok(text) => SdkValue::Text(text),
        Err(e) => SdkValue::Bytes(e.into_bytes()),
    }
}

fn read_file(path: &str) -> Result<Vec<u8>, Usage> {
    std::fs::read(path).map_err(|why| usage(format!("cannot read {path}: {why}")))
}

/// Reads `call`'s command line `words`; `stdin` is read only when a piped
/// positional needs it and no `--from` was given.
pub fn parse(call: &Call, words: &[String], stdin: &mut dyn Read) -> Result<Parsed, Usage> {
    parse_with(call, words, stdin, false)
}

/// [`parse`] of this process's command line: a write input whose Store may
/// take the host worker route is opened but left unread (`Parsed::input`).
pub fn parse_cli(call: &Call, words: &[String]) -> Result<Parsed, Usage> {
    parse_with(call, words, &mut std::io::stdin(), true)
}

fn parse_with(
    call: &Call,
    words: &[String],
    stdin: &mut dyn Read,
    may_defer: bool,
) -> Result<Parsed, Usage> {
    let mut switches = Switches::default();
    let mut positionals: Vec<&str> = Vec::new();
    let mut fields: Vec<(String, SdkValue)> = Vec::new();
    let mut from: Option<String> = None;
    let mut patch: Option<Option<String>> = None;
    let mut scope_folder: Option<String> = None;
    let mut scope_branch: Option<String> = None;
    let mut scope_project: Option<String> = None;
    let mut secret: Option<&Arg> = None;
    let mut i = 0;
    let mut only_positionals = false;
    let mut literal_next = false;
    // the options given so far, to refuse one given twice
    let mut given: Vec<String> = Vec::new();
    while i < words.len() {
        let word = &words[i];
        i += 1;
        if only_positionals
            || std::mem::take(&mut literal_next)
            || !word.starts_with('-')
            || word == "-"
        {
            positionals.push(word);
            continue;
        }
        if word == "--" {
            if call.family == "file" {
                literal_next = true;
            } else {
                only_positionals = true;
            }
            continue;
        }
        let (flag, inline) = match word.split_once('=') {
            Some((flag, inline)) if flag.starts_with("--") => (flag, Some(inline.to_owned())),
            _ => (word.as_str(), None),
        };
        // `file grep -n`: every match already answers its line number
        if call.name() == "file.grep" && word == "-n" {
            continue;
        }
        let (flag, inline) = match (call.name().as_str(), flag.as_bytes()) {
            ("file.grep", b"-i") => ("--ignore-case", None),
            ("file.grep", [b'-', short @ (b'A' | b'B' | b'C'), rest @ ..]) => {
                let flag = match short {
                    b'A' => "--after-context",
                    b'B' => "--before-context",
                    _ => "--context",
                };
                let value =
                    (!rest.is_empty()).then(|| word[2..].trim_start_matches('=').to_owned());
                (flag, value)
            }
            _ => (flag, inline),
        };
        once(call, flag, &mut given)?;
        let take = |i: &mut usize| -> Result<String, Usage> {
            if let Some(inline) = inline.clone() {
                return Ok(inline);
            }
            let next = words
                .get(*i)
                .ok_or_else(|| usage(format!("{flag} needs a value")))?;
            *i += 1;
            Ok(next.clone())
        };
        match flag {
            "-h" | "--help" if inline.is_none() => {
                switches.help = true;
                return Ok(Parsed {
                    args: SdkValue::Null,
                    switches,
                    input: None,
                });
            }
            "--text" if inline.is_none() => {}
            "--json" if inline.is_none() => switches.json = true,
            // `--fail-on` is the doctor's own switch, not a call option
            "--fail-on" if is_doctor(call) => {
                let word = take(&mut i)?;
                switches.fail_on = FailOn::named(&word).ok_or_else(|| {
                    usage(format!(
                        "{}: --fail-on is one of {}, not {word:?}",
                        call.name(),
                        fail_on_words()
                    ))
                })?;
            }
            // the global options of every call (call surface 2.0): the
            // library takes them out of the arguments and checks them
            "--detail" if inline.is_none() => {
                switches.detail = true;
                fields.push((layerfs_api::DETAIL.to_owned(), SdkValue::Bool(true)));
            }
            // who makes the call (#1104); `LAYERFS_CALLER` when not given
            "--caller" => {
                let caller = take(&mut i)?;
                fields.push((layerfs_api::CALLER.to_owned(), SdkValue::Text(caller)));
            }
            // `--with` may be given more than once: its sections add up
            "--with" => {
                let sections = take(&mut i)?;
                sections_known(call, &sections)?;
                match fields
                    .iter_mut()
                    .find(|(name, _)| name == layerfs_api::WITH)
                {
                    Some((_, SdkValue::Text(held))) => {
                        held.push(',');
                        held.push_str(&sections);
                    }
                    _ => fields.push((layerfs_api::WITH.to_owned(), SdkValue::Text(sections))),
                }
            }
            "--progress" if call.arg("on_progress").is_some() => switches.progress = true,
            "--from" if call.args.iter().any(piped) => from = Some(take(&mut i)?),
            "--patch" if call.family == "file" && call.call == "apply" => {
                let has_path = inline.is_some()
                    || words
                        .get(i)
                        .is_some_and(|word| word == "-" || !word.starts_with('-'));
                patch = Some(has_path.then(|| take(&mut i)).transpose()?);
            }
            "--scope" => scope_folder = Some(take(&mut i)?),
            "--scope-branch" => scope_branch = Some(take(&mut i)?),
            "--scope-project" => scope_project = Some(take(&mut i)?),
            "-m" => {
                let text = take(&mut i)?;
                option(call, "message", &text, &mut fields)?;
            }
            _ => {
                let fail = || {
                    // an unquoted command line (`workspace exec host:x git
                    // status --short`) reaches its first option with the
                    // positionals already too many: that is the mistake
                    let on_line: Vec<&Arg> = call.args.iter().filter(|a| !piped(a)).collect();
                    let variadic = call.family == "file" && matches!(call.call, "grep" | "glob");
                    if !variadic && positionals.len() > on_line.len() {
                        let mut given = positionals.clone();
                        given.push(word.as_str());
                        return too_many(call, &on_line, &given);
                    }
                    if flag == "--offset" && call.arg("line").is_some() {
                        return usage(format!(
                            "{}: unknown option --offset; did you mean `--line` (1-based)?",
                            call.name()
                        ));
                    }
                    if flag == "--path" && call.args.iter().any(|arg| arg.name == "path") {
                        return usage(format!(
                            "{}: give the absolute path as a positional argument",
                            call.name()
                        ));
                    }
                    let mut accepted = Vec::new();
                    if call.options.iter().any(|a| a.name == "message") {
                        accepted.push("-m".to_owned());
                    }
                    if call.args.iter().any(piped) {
                        accepted.push("--from".to_owned());
                    }
                    if call.arg("on_progress").is_some() {
                        accepted.push("--progress".to_owned());
                    }
                    accepted.push("--text".to_owned());
                    accepted.push("--json".to_owned());
                    accepted.push("--detail".to_owned());
                    accepted.push("--caller".to_owned());
                    if is_doctor(call) {
                        accepted.push("--fail-on".to_owned());
                    }
                    if !call.with.is_empty() {
                        accepted.push("--with".to_owned());
                    }
                    for opt in call.options {
                        if let Some(flag) = opt.shell {
                            accepted.push(flag.to_owned());
                        } else if opt.kind != Kind::Function && opt.name != "message" {
                            accepted.push(format!("--{}", opt.name.replace('_', "-")));
                        }
                    }
                    if accepted.is_empty() {
                        usage(format!(
                            "{}: unknown option {flag}; this call takes no options",
                            call.name()
                        ))
                    } else {
                        usage(format!(
                            "{}: unknown option {flag}\naccepted options: {}",
                            call.name(),
                            accepted.join(", ")
                        ))
                    }
                };
                // a secret's own flag: its value is all of stdin
                if let Some(arg) = call.options.iter().find(|a| a.shell == Some(flag)) {
                    if inline.is_some() {
                        return Err(usage(format!(
                            "{}: {flag} takes no value; the value is read from stdin",
                            call.name()
                        )));
                    }
                    #[cfg(windows)]
                    if secret.is_some() {
                        return Err(usage("only one private input can be read from stdin"));
                    }
                    secret = Some(arg);
                    continue;
                }
                let Some(name) = flag.strip_prefix("--") else {
                    return Err(fail());
                };
                let name = name.replace('-', "_");
                if let Some(arg) = from_base(call, &name) {
                    let bytes = read_file(&take(&mut i)?)?;
                    if arg.repeat {
                        push_text_option(&mut fields, arg.name, content(bytes));
                    } else {
                        fields.push((arg.name.to_owned(), content(bytes)));
                    }
                    continue;
                }
                match call.options.iter().find(|a| a.name == name) {
                    Some(arg) if arg.shell.is_some() => {
                        return Err(usage(format!(
                            "{}: `{}` is read from stdin only; pass {}",
                            call.name(),
                            arg.name.replace('_', "-"),
                            arg.shell.unwrap_or_default()
                        )));
                    }
                    Some(arg) if arg.kind == Kind::Bool && inline.is_none() => {
                        fields.push((name, SdkValue::Bool(true)))
                    }
                    // a content option (`workspace exec --stdin`): this
                    // process's stdin, read whole
                    Some(arg) if arg.kind == Kind::Content && inline.is_none() => {
                        let mut bytes = Vec::new();
                        stdin
                            .read_to_end(&mut bytes)
                            .map_err(|why| usage(format!("cannot read stdin: {why}")))?;
                        fields.push((name, content(bytes)));
                    }
                    // a repeated option (`--env K=V`): one object of names
                    // to text
                    Some(arg) if arg.repeat && arg.kind == Kind::Text => {
                        let text = take(&mut i)?;
                        push_text_option(&mut fields, &name, SdkValue::Text(text));
                    }
                    Some(arg) if arg.repeat => {
                        let text = take(&mut i)?;
                        let Some((key, value)) = text.split_once('=') else {
                            return Err(usage(format!(
                                "{}: `--{}` is K=V, not {text:?}",
                                call.name(),
                                arg.name.replace('_', "-")
                            )));
                        };
                        let entry = (key.to_owned(), SdkValue::text(value));
                        match fields.iter_mut().find(|(held, _)| *held == name) {
                            Some((_, SdkValue::Map(held))) => {
                                held.retain(|(k, _)| k != key);
                                held.push(entry);
                            }
                            _ => fields.push((name, SdkValue::Map(vec![entry]))),
                        }
                    }
                    Some(arg) if arg.kind != Kind::Function => {
                        let text = take(&mut i)?;
                        fields.push((name, value(call, arg, &text)?));
                    }
                    _ => return Err(fail()),
                }
            }
        }
    }
    if (scope_branch.is_some() || scope_project.is_some()) && scope_folder.is_none() {
        return Err(usage("--scope-branch and --scope-project need --scope"));
    }
    if let Some(folder) = scope_folder {
        let Some(project) = scope_project else {
            return Err(usage("--scope needs --scope-project <store>/<project>"));
        };
        let mut scope = vec![
            ("project".to_owned(), SdkValue::Text(project)),
            ("folder".to_owned(), SdkValue::Text(folder)),
        ];
        if let Some(branch) = scope_branch {
            scope.push(("branch".to_owned(), SdkValue::Text(branch)));
        }
        switches.scope = Some(SdkValue::Map(scope));
    }
    let on_line: Vec<&Arg> = call.args.iter().filter(|a| !piped(a)).collect();
    let required = on_line.iter().filter(|a| !a.optional).count();
    let named = format!("{} {}", call.family, call.call.replace('_', "-"));
    if positionals.len() < required {
        let missing: Vec<String> = (on_line.iter().skip(positionals.len()))
            .filter(|arg| !arg.optional)
            .map(|arg| format!("<{}>", arg.name.replace('_', "-")))
            .collect();
        return Err(usage(format!("{named} is missing {}", missing.join(" "))));
    }
    let variadic_paths = call.family == "file" && call.call == "grep";
    let mut globs: Vec<&str> = Vec::new();
    if call.family == "file" && call.call == "glob" {
        globs = more_globs(&mut positionals, on_line.len());
    }
    if !variadic_paths && positionals.len() > on_line.len() {
        return Err(too_many(call, &on_line, &positionals));
    }
    let absolute = |path: &str| {
        if path.starts_with('/') {
            Ok(())
        } else {
            Err(usage(format!(
                "{named}: paths are absolute; start {path:?} with /"
            )))
        }
    };
    for (arg, word) in on_line.iter().zip(&positionals) {
        if call.family == "file" && matches!(arg.name, "path" | "from" | "to") {
            absolute(word)?;
        }
        if fields.iter().any(|(name, _)| name == arg.name) {
            let flag_name = arg.name.replace('_', "-");
            return Err(usage(format!(
                "{}: give `{flag_name}` positionally or with --{flag_name}-from, not both",
                call.name()
            )));
        }
        fields.push((arg.name.to_owned(), value(call, arg, word)?));
    }
    if variadic_paths && positionals.len() > on_line.len() {
        let paths = &positionals[on_line.len()..];
        for path in paths {
            absolute(path)?;
        }
        if fields.iter().any(|(name, _)| name == "paths") {
            return Err(usage(
                "give extra paths positionally or with --paths, not both",
            ));
        }
        fields.push((
            "paths".to_owned(),
            SdkValue::List(paths.iter().copied().map(SdkValue::text).collect()),
        ));
    }
    if !globs.is_empty() {
        if fields.iter().any(|(name, _)| name == "patterns") {
            return Err(usage(
                "give extra patterns positionally or with --patterns, not both",
            ));
        }
        fields.push((
            "patterns".to_owned(),
            SdkValue::List(globs.into_iter().map(SdkValue::text).collect()),
        ));
    }
    if let Some(arg) = secret {
        if from.is_none() && call.args.iter().any(piped) {
            return Err(usage(format!(
                "{}: stdin holds `{}`; give the content with --from <file>",
                call.name(),
                arg.name.replace('_', "-")
            )));
        }
        let mut bytes = Vec::new();
        stdin
            .read_to_end(&mut bytes)
            .map_err(|why| usage(format!("cannot read stdin: {why}")))?;
        // one line ending is the terminal's or `echo`'s, not the secret's
        if bytes.ends_with(b"\n") {
            bytes.pop();
            if bytes.ends_with(b"\r") {
                bytes.pop();
            }
        }
        fields.push((arg.name.to_owned(), content(bytes)));
    }
    for arg in call.options.iter().filter(|a| a.required) {
        if !fields.iter().any(|(name, _)| name == arg.name) {
            return Err(usage(format!(
                "{}: {} is required",
                call.name(),
                flag_of(arg)
            )));
        }
    }
    if let Some(patch_path) = patch {
        if patch_path.is_some() && from.is_some() {
            return Err(usage(
                "give the patch filename once, with --patch or --from",
            ));
        }
        let path = patch_path.or(from);
        let mut bytes = Vec::new();
        const MAX_PATCH: u64 = 1024 * 1024;
        let read = match path.as_deref() {
            None | Some("-") => stdin.take(MAX_PATCH + 1).read_to_end(&mut bytes),
            Some(path) => std::fs::File::open(path)
                .and_then(|file| file.take(MAX_PATCH + 1).read_to_end(&mut bytes)),
        };
        read.map_err(|why| usage(format!("cannot read patch: {why}")))?;
        if bytes.len() as u64 > MAX_PATCH {
            return Err(usage("patch exceeds 1 MiB"));
        }
        let text = String::from_utf8(bytes).map_err(|_| usage("patch is not UTF-8"))?;
        fields.push(("changes".to_owned(), SdkValue::Text(text)));
        return Ok(Parsed {
            args: SdkValue::Map(fields),
            switches,
            input: None,
        });
    }
    let mut input = None;
    for arg in call.args.iter().filter(|a| piped(a)) {
        // a scoped apply checks every change's path before the call
        let scoped = switches.scope.is_some() && arg.kind == Kind::Json;
        let project = fields.iter().find(|(name, _)| name == "project");
        let defer = may_defer
            && secret.is_none()
            && !scoped
            && matches!(project, Some((_, SdkValue::Text(project)))
                if layerfs_api::cli_defers(&call.name(), project));
        if defer {
            let (source, file): (Box<dyn Read + Send>, _) = match &from {
                Some(path) => {
                    let file = std::fs::File::open(path)
                        .map_err(|why| usage(format!("cannot read {path}: {why}")))?;
                    // a FIFO or device is read once, like a pipe
                    let shared = file
                        .metadata()
                        .is_ok_and(|meta| meta.is_file())
                        .then(|| file.try_clone().ok())
                        .flatten();
                    (Box::new(file), shared)
                }
                None => (Box::new(std::io::stdin()), stdin_file()),
            };
            let (kind, placeholder) = match arg.kind {
                Kind::Json => (
                    layerfs_api::CliInputKind::Changes,
                    SdkValue::List(Vec::new()),
                ),
                _ => (
                    layerfs_api::CliInputKind::Content,
                    SdkValue::Bytes(Vec::new()),
                ),
            };
            input = Some(layerfs_api::CliInput { kind, source, file });
            fields.push((arg.name.to_owned(), placeholder));
            continue;
        }
        let bytes = match &from {
            Some(path) => read_file(path)?,
            None => {
                let mut bytes = Vec::new();
                stdin
                    .read_to_end(&mut bytes)
                    .map_err(|why| usage(format!("cannot read stdin: {why}")))?;
                bytes
            }
        };
        let piped_value = if arg.kind == Kind::Json {
            let text = String::from_utf8(bytes).map_err(|_| usage("stdin is not UTF-8 JSON"))?;
            json::parse(&text).map_err(|why| usage(format!("stdin is not JSON: {}", why.0)))?
        } else {
            content(bytes)
        };
        fields.push((arg.name.to_owned(), piped_value));
    }
    Ok(Parsed {
        args: SdkValue::Map(fields),
        switches,
        input,
    })
}

/// Keep a single repeated text option's original SDK shape until it repeats.
fn push_text_option(fields: &mut Vec<(String, SdkValue)>, name: &str, value: SdkValue) {
    match fields.iter_mut().find(|(field, _)| field == name) {
        Some((_, SdkValue::List(items))) => items.push(value),
        Some((_, held)) => *held = SdkValue::List(vec![std::mem::take(held), value]),
        None => fields.push((name.to_owned(), value)),
    }
}

/// The shell flag that gives option `arg`: its stdin flag for a secret.
fn flag_of(arg: &Arg) -> String {
    match arg.shell {
        Some(flag) => flag.to_owned(),
        None => format!("--{}", arg.name.replace('_', "-")),
    }
}

/// Refuses a `--with` that names a section the call does not take: the
/// table says which it takes, so this is a wrong command line.
fn sections_known(call: &Call, sections: &str) -> Result<(), Usage> {
    let names = sections.split(',').map(str::trim).filter(|n| !n.is_empty());
    for name in names {
        if call.section(name).is_some() {
            continue;
        }
        let takes: Vec<&str> = call.with.iter().map(|section| section.name).collect();
        return Err(usage(match takes.is_empty() {
            true => format!(
                "{}: --with names `{name}`, and this call takes no section",
                call.name()
            ),
            false => format!(
                "{}: --with names `{name}`; this call takes {}",
                call.name(),
                takes.join(", ")
            ),
        }));
    }
    Ok(())
}

/// The optional `Text` argument whose `--<arg>-from` form `name` names.
fn from_base<'a>(call: &'a Call, name: &str) -> Option<&'a Arg> {
    let base = name.strip_suffix("_from")?;
    #[cfg(windows)]
    if call.arg(base).is_some_and(|arg| arg.shell.is_some()) {
        // The controller is available only on stdin, never from a file.
        return None;
    }
    call.arg(base)
        .filter(|a| a.optional && a.kind == Kind::Text)
}

/// Refuses option `flag` given a second time, naming it: only `--with`
/// (its sections add up) and an option the row marks `repeat` (`--env`)
/// may be given more than once (RF re-check N-F). `-m` is `--message`, and
/// both underscored inline spellings and non-repeating `--<option>-from`
/// share their canonical `--<option>`.
fn once(call: &Call, flag: &str, given: &mut Vec<String>) -> Result<(), Usage> {
    let canonical = match flag {
        "-m" => "--message".to_owned(),
        flag => flag
            .strip_prefix("--")
            .and_then(|name| {
                let name = name.replace('-', "_");
                from_base(call, &name)
                    .map(|arg| {
                        let stem = arg.name.replace('_', "-");
                        if call.options.iter().any(|opt| opt.name == arg.name) {
                            format!("--{stem}")
                        } else {
                            format!("--{stem}-from")
                        }
                    })
                    .or_else(|| {
                        call.options
                            .iter()
                            .find(|arg| arg.name == name)
                            .map(|arg| format!("--{}", arg.name.replace('_', "-")))
                    })
            })
            .unwrap_or_else(|| flag.to_owned()),
    };
    let repeat = canonical.strip_prefix("--").is_some_and(|name| {
        let name = name.replace('-', "_");
        call.options
            .iter()
            .any(|arg| arg.repeat && arg.name == name)
    });
    if canonical == "--with" || repeat {
        return Ok(());
    }
    if given.iter().any(|seen| seen == &canonical) {
        return Err(usage(format!(
            "{}: {canonical} is given more than once; give it once",
            call.name()
        )));
    }
    given.push(canonical);
    Ok(())
}

fn option(
    call: &Call,
    name: &str,
    text: &str,
    fields: &mut Vec<(String, SdkValue)>,
) -> Result<(), Usage> {
    let arg = call
        .options
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| usage(format!("{} takes no {name}", call.name())))?;
    fields.push((name.to_owned(), value(call, arg, text)?));
    Ok(())
}

/// Stdin as a file sharing its offset when it is a regular file (a
/// redirected `file apply` list), so the list can be checked before it is
/// sent; None for a pipe or terminal (a piped list is spooled first).
#[cfg(unix)]
fn stdin_file() -> Option<std::fs::File> {
    use std::os::fd::AsFd;
    let file = std::fs::File::from(std::io::stdin().as_fd().try_clone_to_owned().ok()?);
    file.metadata()
        .is_ok_and(|meta| meta.is_file())
        .then_some(file)
}

/// No shared stdin file off Unix, where no host worker runs.
#[cfg(not(unix))]
fn stdin_file() -> Option<std::fs::File> {
    None
}
