//! One command line, start to exit code.
use crate::parse::{is_doctor, parse_cli, Usage};
use crate::{help, output, view, worker};
use layerfs_api::Scope;
use layerfs_protocol::sdk::SdkValue;
use std::io::{IsTerminal, Write};
use std::process::ExitCode;

/// The command line is wrong; nothing was called.
pub const USAGE: u8 = 2;
/// LayerFS refused or failed the call.
pub const REFUSED: u8 = 125;

/// Runs `words` (the arguments after `layerfs`).
pub fn main(words: Vec<String>) -> ExitCode {
    match words.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => {
            let topic: Vec<&str> = words
                .iter()
                .skip(1)
                .map(String::as_str)
                .filter(|word| *word != "--text")
                .collect();
            help::print(&topic)
        }
        Some("--version") => {
            let options: Vec<_> = words[1..]
                .iter()
                .map(String::as_str)
                .filter(|word| *word != "--text")
                .collect();
            match options.as_slice() {
                [] => output::print(&format!("layerfs {}\n", env!("CARGO_PKG_VERSION"))),
                ["--json"] => crate::discovery::version(),
                _ => wrong("use layerfs --version [--json]".to_owned()),
            }
        }
        #[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
        Some("worker")
            if words.get(1).map(String::as_str) == Some("--host") && words.len() == 2 =>
        {
            worker::host_main()
        }
        Some("worker") if words.len() == 1 => worker::main(),
        #[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
        Some("sandbox")
            if words.len() == 3
                && words.get(1).map(String::as_str) == Some("gc")
                && words[2] == "--trigger" =>
        {
            crate::gc_trigger::main()
        }
        Some(family) => {
            let Some(name) = words.get(1) else {
                return help::print(&[family]);
            };
            if name == "-h" || name == "--help" {
                return help::print(&[family]);
            }
            // a call's shell name has `-` for its `_` (`workspace exec-cancel`)
            match layerfs_api::find(&format!("{family}.{}", name.replace('-', "_"))) {
                Some(call) => one(call, &words[2..]),
                None => match layerfs_api::families().iter().find(|f| f.name == family) {
                    Some(fam) => {
                        let target = name.replace('-', "_");
                        let calls = fam.calls().iter().map(|c| c.call);
                        let suggestion = match closest(&target, calls, 3) {
                            Some(call) => format!(
                                "; did you mean `layerfs {family} {}`?",
                                call.replace('_', "-")
                            ),
                            None => String::new(),
                        };
                        wrong(format!(
                            "no call `{family} {name}`; `layerfs help {family}` lists them{suggestion}"
                        ))
                    }
                    None => {
                        let names = layerfs_api::families().iter().map(|f| f.name);
                        let suggestion = match closest(family, names, 2) {
                            Some(best) => format!("; did you mean `layerfs {best}`?"),
                            None => String::new(),
                        };
                        wrong(format!(
                            "no command `{family}`; `layerfs help` lists them{suggestion}"
                        ))
                    }
                },
            }
        }
    }
}

/// The name in `names` nearest `target` (the first of the nearest), when
/// it is at most `max` edits away.
fn closest<'a>(target: &str, names: impl Iterator<Item = &'a str>, max: usize) -> Option<&'a str> {
    let mut best: Option<(usize, &str)> = None;
    for name in names {
        let distance = lev(target, name);
        if best.is_none_or(|(d, _)| distance < d) {
            best = Some((distance, name));
        }
    }
    best.filter(|(d, _)| *d <= max).map(|(_, name)| name)
}

fn lev(a: &str, b: &str) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.chars().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        prev.copy_from_slice(&curr);
    }
    prev[b.len()]
}

pub fn wrong(message: String) -> ExitCode {
    output::diagnostic(&format!("layerfs: {message}"));
    ExitCode::from(USAGE)
}

/// A wrong command line of `call`: the message, the call's usage line and
/// where its help is.
fn wrong_call(call: &layerfs_api::Call, message: String) -> ExitCode {
    let name = format!("{} {}", call.family, call.call.replace('_', "-"));
    output::diagnostic(&format!(
        "layerfs: {message}\nusage: {}\n`layerfs help {name}` for more",
        help::usage(call)
    ));
    ExitCode::from(USAGE)
}

/// One call of the table, made once.
fn one(call: &layerfs_api::Call, words: &[String]) -> ExitCode {
    let parsed = match parse_cli(call, words) {
        Ok(parsed) => parsed,
        Err(Usage(message)) => return wrong_call(call, message),
    };
    let switches = parsed.switches;
    if switches.help {
        return output::print(&help::call_help(call));
    }
    let mut args = parsed.args;
    let text = !switches.json;
    // a doctor's readable form is made from its long form (layerfs-project#227
    // §3.2): one line per node that is not `ok`, then the counts
    if text && is_doctor(call) && !switches.detail {
        if let SdkValue::Map(fields) = &mut args {
            fields.push((layerfs_api::DETAIL.to_owned(), SdkValue::Bool(true)));
        }
    }
    let scope = match switches.scope.as_ref().map(Scope::parse).transpose() {
        Ok(scope) => scope,
        Err(refusal) => return output::refusal(&refusal, switches.detail, text),
    };
    // Install the mask before the call starts any thread.
    let doctor = is_doctor(call);
    let upgrade = (call.name() == "store.upgrade").then(|| args.get_text("store").unwrap_or(""));
    let write_test = call.name() == "backup.test_write";
    let verify = matches!(call.name().as_str(), "store.verify" | "project.verify");
    if doctor || verify || write_test || upgrade.is_some() {
        if let Err(error) = crate::signals::cancel_on_signal(upgrade, switches.detail, text) {
            let refusal = layerfs_api::refusal::public(layerfs_protocol::sdk::SdkRefusal {
                code: "Failed".to_owned(),
                message: format!("the signal handler could not start: {error}"),
                detail: SdkValue::Null,
            });
            return output::refusal(&refusal, switches.detail, text);
        }
    }
    let patch = call.name() == "commit.diff"
        && args
            .get_text(layerfs_api::WITH)
            .is_some_and(|sections| sections.split(',').any(|section| section.trim() == "patch"));
    let (progress, stream) = (switches.progress, switches.stream);
    let is_term =
        std::io::stderr().is_terminal() && std::env::var_os("LAYERFS_PROGRESS_JSON").is_none();
    let mut last_progress_len = 0;
    let mut progress_start: Option<std::time::Instant> = None;
    let mut stdout_error = None;
    let mut send = |event: SdkValue| {
        if progress && event.get("progress").is_some() {
            let mut err = std::io::stderr().lock();
            if is_term {
                let p = event.get("progress").unwrap();
                let phase = p.get_text("phase").unwrap_or("");
                let done = p.get_int("done");
                let total = p.get_int("total");
                let now = std::time::Instant::now();
                let start = *progress_start.get_or_insert(now);
                let elapsed = (now - start).as_secs_f64();
                let status = output::progress_line(phase, done, total, elapsed);
                let len = status.chars().count();
                let pad = if last_progress_len > len {
                    " ".repeat(last_progress_len - len)
                } else {
                    String::new()
                };
                last_progress_len = len;
                let _ = write!(err, "\r{status}{pad}");
                let _ = err.flush();
            } else if let Some(progress) = event.get("progress") {
                // one event, one line: `{"phase","done","total"}` and what
                // else the call sends beside them
                let _ = writeln!(err, "{}", layerfs_home::json::print(progress));
            }
        } else if stream {
            let bytes = match event.get("bytes") {
                Some(SdkValue::Bytes(bytes)) => bytes.as_slice(),
                Some(SdkValue::Text(text)) => text.as_bytes(),
                _ => return,
            };
            match event.get_text("stream") {
                Some("stdout") if stdout_error.is_none() => {
                    stdout_error = std::io::stdout().lock().write_all(bytes).err();
                }
                Some("stderr") => {
                    let _ = std::io::stderr().lock().write_all(bytes);
                }
                _ => {}
            }
        }
    };
    let outcome =
        layerfs_api::call_cli(scope.as_ref(), &call.name(), args, parsed.input, &mut send);
    // first thing after the call: a signal from now on changes nothing
    // (signals.rs names the residual window)
    crate::signals::answered();
    if doctor || verify || write_test {
        layerfs_api::cancel::clear();
    }
    if is_term && last_progress_len > 0 {
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r{}\r", " ".repeat(last_progress_len));
        let _ = err.flush();
    }
    // the Stores this one call opened close and its idle Sandbox daemon
    // sessions end before the process does; bounded, the result is ready
    layerfs_api::close();
    // `workspace exec` exits with the command's own code in every form
    // (call surface 2.0); its result JSON is still printed, its readable
    // form is the command's own output, and `--stream` wrote that itself
    let exits = call.arg("stream").is_some();
    let value = match outcome {
        // a deferred input that is not JSON is a wrong command line: it
        // was rejected before the first change was sent
        Err(refusal) if refusal.detail.get("cli_usage").is_some() => {
            return wrong_call(call, refusal.message)
        }
        Err(refusal) => return output::refusal(&refusal, switches.detail, text),
        Ok(value) => value,
    };
    let printed = match (exits, stream, text) {
        (true, true, _) => stdout_error.map_or_else(|| std::io::stdout().flush(), Err),
        (true, false, true) => view::exec(&value),
        (false, _, true) if doctor => output::write_stdout(&output::doctor_text(&value)),
        (false, _, true) if verify => output::write_stdout(&output::verify_text(&value)),
        (false, _, true) => view::show(call, words, &value, patch),
        (_, _, false) => output::write_result(&value, false, call.form),
    };
    let command_exit = exits.then(|| value.get_int("exit_code")).flatten();
    let fail = fails(&value, call, switches.fail_on);
    output::completed(printed, text, command_exit, fail)
}

/// Whether the doctor's rollup matches `--fail-on` or the bucket write
/// test reported a failed step or retained object.
fn fails(value: &SdkValue, call: &layerfs_api::Call, fail_on: layerfs_api::FailOn) -> bool {
    (is_doctor(call) && fail_on.fails(output::doctor_status(value)))
        || (call.name() == "backup.test_write" && value.get("ok") == Some(&SdkValue::Bool(false)))
}
