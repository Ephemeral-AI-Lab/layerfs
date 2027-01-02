//! One command line, start to exit code.
use crate::parse::{is_doctor, parse_cli, Usage};
use crate::{help, output, planned_removals, view, worker};
use layerfs_api::Scope;
use layerfs_protocol::sdk::SdkValue;
use std::io::{IsTerminal, Write};
use std::process::ExitCode;

/// The command line is wrong; nothing was called.
pub const USAGE: u8 = 2;
/// LayerFS refused or failed the call.
pub const REFUSED: u8 = 125;
/// The call stopped cleanly on a stop request before completing.
pub const STOPPED: u8 = 130;
/// A second `SIGINT` or `SIGTERM` ended the process before its answer was
/// written in full: the call's outcome is unknown (owner decision I2).
pub const UNKNOWN: u8 = 3;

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
                    None if family.starts_with('-') => wrong(options_first(&words)),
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

/// The refusal of a command line that starts with an option (`layerfs
/// --caller me machine list`): options go after the call, so it shows the
/// same words in that order when a family and its call follow.
fn options_first(words: &[String]) -> String {
    let first = &words[0];
    let call_at = (1..words.len().saturating_sub(1)).find(|&at| {
        let name = format!("{}.{}", words[at], words[at + 1].replace('-', "_"));
        layerfs_api::find(&name).is_some()
    });
    match call_at {
        Some(at) => {
            let line: Vec<String> = (words[at..].iter().chain(&words[..at]))
                .map(|word| crate::view::quote(word))
                .collect();
            format!(
                "no command `{first}`; options go after the call: `layerfs {}`",
                line.join(" ")
            )
        }
        None => format!(
            "no command `{first}`; options go after the call: `layerfs <family> <call> [arguments] [options]`"
        ),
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
    // plain text in every form, before the call and so before its progress
    // and its refusal: a client reads the refusal as the last line
    if let Some(removal) = planned_removals::used(call, &args) {
        output::diagnostic(&removal.line());
    }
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
    let verify = matches!(call.name().as_str(), "store.verify" | "project.verify");
    let stop = layerfs_api::Stop::new();
    if call.handles_stop() {
        if let Err(error) = crate::signals::stop_on_signal(&stop) {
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
    let progress = switches.progress;
    let is_term =
        std::io::stderr().is_terminal() && std::env::var_os("LAYERFS_PROGRESS_JSON").is_none();
    let mut last_progress_len = 0;
    let mut progress_clock = output::PhaseClock::default();
    let mut send = |event: SdkValue| {
        if progress && event.get("progress").is_some() {
            let mut err = std::io::stderr().lock();
            if is_term {
                let p = event.get("progress").unwrap();
                let phase = p.get_text("phase").unwrap_or("");
                let done = p.get_int("done");
                let total = p.get_int("total");
                let elapsed = progress_clock.elapsed(phase, std::time::Instant::now());
                let mut status = output::progress_line(phase, done, total, elapsed);
                if phase == "content" {
                    if let (Some(d), Some(t)) = (done, total.filter(|&t| t > 0)) {
                        let pct = (i128::from(d.max(0)) * 100 / i128::from(t)).min(100);
                        status.push_str(&format!("  {pct}%"));
                    }
                    if elapsed > 0.5 {
                        if let (Some(packs_s), Some(bytes_s)) =
                            (p.get_int("packs_per_sec"), p.get_int("bytes_per_sec"))
                        {
                            let mib_s = bytes_s as f64 / (1024.0 * 1024.0);
                            let done_all = matches!(
                                (done, total),
                                (Some(d), Some(t)) if t > 0 && d >= t
                            ) || matches!(
                                (p.get_int("packs"), p.get_int("packs_total")),
                                (Some(pc), Some(pt)) if pt > 0 && pc >= pt
                            );
                            let show_eta = elapsed >= 1.0;
                            let eta = match (p.get_int("bytes"), p.get_int("bytes_total")) {
                                (Some(b), Some(bt))
                                    if show_eta && !done_all && bytes_s > 0 && bt > b =>
                                {
                                    let secs =
                                        (i128::from(bt) - i128::from(b) + i128::from(bytes_s) - 1)
                                            / i128::from(bytes_s);
                                    format!(", ~{secs}s left")
                                }
                                _ => String::new(),
                            };
                            status
                                .push_str(&format!("  ({packs_s} packs/s, {mib_s:.1} MiB/s{eta})"));
                        }
                    }
                }
                if let Some(alive_ms) = p.get_int("alive_ms") {
                    status.push_str(&format!("  ({:.1}s)", alive_ms as f64 / 1000.0));
                }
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
                let _ = writeln!(err, "{}", output::json_line(progress));
            }
        }
    };
    let outcome = layerfs_api::call_cli_with_stop(
        scope.as_ref(),
        &call.name(),
        args,
        parsed.input,
        &mut send,
        &stop,
    );
    if is_term && last_progress_len > 0 {
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r{}\r", " ".repeat(last_progress_len));
        let _ = err.flush();
    }
    // the Stores this one call opened close and its idle Sandbox daemon
    // sessions end before the process does; bounded, the result is ready
    layerfs_api::close();
    // `workspace exec` exits with the command's own code in every form
    // (call surface 2.0); its result JSON is still printed, and its
    // readable form is the command's own output
    let exits = call.name() == "workspace.exec";
    let value = match outcome {
        Err(refusal) => {
            // a deferred `file apply` input that is not JSON is a wrong
            // command line, as when the CLI reads it itself
            if layerfs_api::take_input_not_json() {
                let why = refusal
                    .message
                    .strip_prefix("the input is not JSON: ")
                    .unwrap_or(&refusal.message);
                return wrong_call(call, format!("stdin is not JSON: {why}"));
            }
            return crate::signals::answered(output::refusal(&refusal, switches.detail, text));
        }
        // a command's output and a patch are printed as they are
        Ok(value) if !text || exits || patch => value,
        Ok(value) if doctor || verify => output::printable(value, &[]),
        Ok(value) => view::printable(call, value),
    };
    let printed = match (exits, text) {
        (true, true) => view::exec(&value),
        (false, true) if doctor => output::write_stdout(&output::doctor_text(&value)),
        (false, true) if verify => output::write_stdout(&output::verify_text(&value)),
        (false, true) => view::show(call, words, &value, patch),
        (_, false) => output::write_result(&value, false, call.form),
    };
    let command_exit = exits.then(|| value.get_int("exit_code")).flatten();
    let fail = fails(&value, call, switches.fail_on);
    crate::signals::answered(output::completed(printed, text, command_exit, fail))
}

/// Whether the doctor's rollup matches `--fail-on` or the bucket write
/// test reported a failed step or retained object.
fn fails(value: &SdkValue, call: &layerfs_api::Call, fail_on: layerfs_api::FailOn) -> bool {
    (is_doctor(call) && fail_on.fails(output::doctor_status(value)))
        || (call.name() == "backup.test_write" && value.get("ok") == Some(&SdkValue::Bool(false)))
}
