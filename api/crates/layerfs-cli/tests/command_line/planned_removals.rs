//! A call or option planned for removal (layerfs-project#528) still works
//! and says so in one line on stderr; stdout, the refusal and the exit code
//! stay as they were. What it says to use instead is in this build.
use crate::common;
use common::{layerfs, run, tempdir, text};
use layerfs_api::Kind;
use layerfs_cli::planned_removals::{of_call, of_machine_option, used, DETAILS};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

fn code(home: &Path, words: &[&str]) -> (Option<i32>, String, String) {
    let out = run(&mut layerfs(home, words));
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

#[test]
fn a_planned_removal_warns_once_and_answers_as_before() {
    let home = tempdir("removals");
    // an option with something to do instead: the same answer without it
    let host = layerfs_api::names::HOST_MACHINE;
    let (exit, plain, err) = code(&home, &["store", "list"]);
    assert_eq!((exit, err.as_str()), (Some(0), ""));
    for format in ["--json", "--text"] {
        let (exit, out, err) = code(&home, &["store", "list", "--machine", host, format]);
        assert_eq!(exit, Some(0), "{err}");
        assert_eq!(
            err,
            "`--machine` on `layerfs store list` is planned for removal in a later release. \
             Leave it out to list every Store.\n"
        );
        if format == "--json" {
            assert_eq!(out, plain);
        }
    }
    // a refusal stays one JSON line, the last one
    let (exit, out, err) = code(&home, &["backup", "doctor", "nope"]);
    assert_eq!((exit, out.as_str()), (Some(125), ""), "{err}");
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 2, "{err}");
    assert_eq!(
        lines[0],
        format!(
            "`layerfs backup doctor` is planned for removal in a later release. Its replacement \
             is not available yet, so keep using it for now. Details: {DETAILS}"
        )
    );
    let refusal = layerfs_api::json::parse(lines[1]).unwrap();
    assert_eq!(refusal.get_text("error"), Some("NotFound"));
    // with --progress too: the one plain line comes first, then only JSON
    let (exit, _, err) = code(&home, &["store", "create", "shop"]);
    assert_eq!(exit, Some(0), "{err}");
    let words = ["store", "move", "shop", "nowhere", "--progress", "--json"];
    let (exit, out, err) = code(&home, &words);
    assert_eq!((exit, out.as_str()), (Some(125), ""), "{err}");
    let mut lines = err.lines();
    let first = lines.next().unwrap();
    assert!(
        first.starts_with("`layerfs store move` is planned"),
        "{err}"
    );
    let rest: Vec<&str> = lines.collect();
    assert!(!rest.is_empty(), "{err}");
    for line in rest {
        assert!(layerfs_api::json::parse(line).is_ok(), "{line}");
    }
    common::remove_home(&home);
}

#[test]
fn help_marks_a_planned_removal_and_only_a_call_that_runs_warns() {
    let home = tempdir("removals-help");
    let (exit, out, err) = code(&home, &["machine", "doctor", "--help"]);
    assert_eq!((exit, err.as_str()), (Some(0), ""));
    assert!(
        out.contains("Use `layerfs home doctor --full` instead."),
        "{out}"
    );
    let (_, out, _) = code(&home, &["help", "store"]);
    let marked = |call: &str| {
        let line = out
            .lines()
            .find(|line| line.split_whitespace().next() == Some(call));
        line.unwrap().ends_with("(planned for removal)")
    };
    assert!(marked("attach") && !marked("connect"), "{out}");
    let (_, out, _) = code(&home, &["help"]);
    assert!(out.contains(DETAILS), "{out}");
    // the top help names every option that goes, and each family with a call that does
    let (_, planned) = out.split_once("Planned for removal").unwrap();
    let planned = planned.split_once("Details:").unwrap().0;
    for call in layerfs_api::calls() {
        let option = of_machine_option(call).is_some();
        if of_call(call).is_some() || option {
            assert!(planned.contains(call.family), "{}: {planned}", call.name());
        }
        if option || (call.family == "store" && of_call(call).is_some()) {
            assert!(planned.contains(call.call), "{}: {planned}", call.name());
        }
    }
    // a wrong command line: nothing was called
    let (exit, _, err) = code(&home, &["machine", "doctor"]);
    assert_eq!(exit, Some(2));
    assert!(!err.contains("planned for removal"), "{err}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn each_call_that_takes_a_machine_or_a_bucket_is_covered_and_no_other() {
    let args = SdkValue::map([("machine", SdkValue::text("m"))]);
    for call in layerfs_api::calls() {
        let name = call.name();
        let machine = (call.args.iter().chain(call.options)).any(|arg| arg.name == "machine");
        let planned = machine || matches!(call.family, "machine" | "backup");
        assert_eq!(used(call, &args).is_some(), planned, "{name}");
        // without the option, only a call that goes as a whole
        let bare = used(call, &SdkValue::map([])).is_some();
        assert_eq!(bare, of_call(call).is_some(), "{name}");
    }
}

/// `store doctor` checks a machine's reach only when `--machine` names it, so
/// leaving the option out is no way over.
#[test]
fn store_doctor_keeps_its_machine_option() {
    let doctor = layerfs_api::find("store.doctor").unwrap();
    let line = of_machine_option(doctor).unwrap().line();
    assert!(line.contains("keep using it for now"), "{line}");
}

/// A line may send people only to what they can run now.
#[test]
fn what_a_removal_says_to_use_instead_is_in_this_build() {
    let mut named = 0;
    for call in layerfs_api::calls() {
        for removal in [of_call(call), of_machine_option(call)]
            .into_iter()
            .flatten()
        {
            let line = removal.line();
            let (_, instead) = line.split_once(" in a later release. ").unwrap();
            for command in instead.split('`').skip(1).step_by(2) {
                let mut words = command.split_whitespace();
                assert_eq!(words.next(), Some("layerfs"), "{line}");
                let family = words.next().unwrap();
                let name = format!("{family}.{}", words.next().unwrap().replace('-', "_"));
                let found = layerfs_api::find(&name).unwrap_or_else(|| panic!("{name}: {line}"));
                for option in words.filter_map(|word| word.strip_prefix("--")) {
                    let known = (found.options.iter())
                        .any(|o| o.name.replace('_', "-") == option && o.kind != Kind::Function);
                    assert!(known, "{name} --{option}: {line}");
                }
                assert!(
                    of_call(found).is_none(),
                    "{name} is planned for removal too"
                );
                named += 1;
            }
        }
    }
    assert!(named > 0);
}
