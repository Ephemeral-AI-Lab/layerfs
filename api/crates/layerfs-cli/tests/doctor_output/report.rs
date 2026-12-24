//! The doctors on the command line (layerfs-project#227 §3.2): `layerfs
//! home doctor` prints its node tree (JSON, or `--text`: one line per node
//! that is not `ok`, then the counts), exits 0 whatever it finds and changes
//! nothing; `--fail-on` exits 1 when the answer's rollup reaches the status
//! it names; `layerfs home leftovers` and `layerfs home prune` are gone
//! (spec v20: LayerFS removes leftovers itself). The calls reach the walk
//! (S1 piece C): built `--no-run` until integration, except the pure
//! `--fail-on` test.
use layerfs_api::home::{self, paths, private_dir};
use layerfs_api::{FailOn, Status};
use layerfs_cli::output::doctor_status;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const LAYERFS: &str = env!("CARGO_BIN_EXE_layerfs");

/// A home that is not there yet, alone in a fresh folder.
fn home_path(tag: &str) -> PathBuf {
    crate::common::tempdir(&format!("doctor-{tag}")).join("home")
}

fn layerfs(home: &Path, words: &[&str]) -> std::process::Output {
    Command::new(LAYERFS)
        .args(words)
        .env("LAYERFS_ROOT", crate::root::root_of(home))
        .output()
        .unwrap()
}

/// A home whose Store record `bad` does not parse: the home's
/// `home.record` error.
fn bad_record(home: &Path) {
    home::open(home).unwrap();
    let bad = paths::store_record(home, "bad");
    private_dir(bad.parent().unwrap()).unwrap();
    std::fs::write(&bad, "{not json").unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn home_doctor_reports_an_absent_home_and_makes_none() {
    let home = home_path("clean");
    let out = layerfs(&home, &["home", "doctor", "--detail", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report = layerfs_home::json::parse(String::from_utf8(out.stdout).unwrap().trim()).unwrap();
    assert_eq!(report.get_text("id"), Some("home"), "{report:?}");
    for key in ["status", "observed_at", "took_ms"] {
        assert!(report.get(key).is_some(), "{key}: {report:?}");
    }
    assert!(!home.exists(), "the doctor made the home");
    let text = layerfs(&home, &["home", "doctor", "--text"]);
    assert_eq!(text.status.code(), Some(0));
    let text = String::from_utf8(text.stdout).unwrap();
    // the count line last
    let last = text.lines().last().unwrap_or("");
    assert!(last.contains("counts: "), "{text}");
    assert!(!home.exists(), "the doctor made the home");
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

#[test]
fn home_doctor_text_names_each_node_that_is_not_ok() {
    let home = home_path("bad");
    bad_record(&home);
    let out = layerfs(&home, &["home", "doctor", "--text"]);
    // a report, not a refusal: exit 0
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    // the home's record check names it (conformance R4 F5), worst first:
    // the first line is an error
    let lines: Vec<&str> = text.lines().collect();
    let words = |line: &str| {
        line.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(words(lines[0])[1], "error", "{text}");
    let home_line = (lines.iter())
        .find(|line| words(line).first().map(String::as_str) == Some("home"))
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(words(home_line)[1], "error", "{text}");
    assert_eq!(words(home_line)[2], "home.record:", "{text}");
    assert!(home_line.contains("bad"), "{text}");
    // no shell line repairs a record that does not parse: no fix
    assert!(!home_line.contains("fix: "), "{text}");
    assert!(lines.last().unwrap().contains("counts: "), "{text}");
    assert!(lines.last().unwrap().contains("error"), "{text}");
    // the JSON short form: the path to the home's error, no `ok`
    let json = layerfs(&home, &["home", "doctor", "--json"]);
    let json = layerfs_api::json::parse(String::from_utf8_lossy(&json.stdout).trim()).unwrap();
    assert!(json.get("ok").is_none(), "{json:?}");
    assert_eq!(json.get_text("status"), Some("error"), "{json:?}");
    assert_eq!(json.get_text("check"), Some("home.record"), "{json:?}");
    assert_eq!(
        layerfs(&home, &["home", "doctor", "--all"]).status.code(),
        Some(2)
    );
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

#[test]
fn doctor_fail_on_gates_on_the_rollup() {
    let home = home_path("fail-on");
    // the gate follows the answer's worst status, whatever else it holds
    for word in ["never", "error", "warning", "not_checked"] {
        let out = layerfs(&home, &["home", "doctor", "--json", "--fail-on", word]);
        let report =
            layerfs_api::json::parse(String::from_utf8(out.stdout.clone()).unwrap().trim())
                .unwrap();
        let gated = FailOn::named(word).unwrap().fails(doctor_status(&report));
        assert_eq!(out.status.code(), Some(i32::from(gated)), "{word}: {out:?}");
    }
    // an error is reported on stdout and gates every word but `never`
    bad_record(&home);
    let out = layerfs(&home, &["home", "doctor", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    for (word, code) in [
        ("never", 0),
        ("error", 1),
        ("warning", 1),
        ("not_checked", 1),
    ] {
        let out = layerfs(&home, &["home", "doctor", "--json", "--fail-on", word]);
        assert_eq!(out.status.code(), Some(code), "{word}: {out:?}");
        let report =
            layerfs_api::json::parse(String::from_utf8(out.stdout).unwrap().trim()).unwrap();
        assert_eq!(doctor_status(&report), Status::Error, "{report:?}");
    }
    // `--text` gates the same
    let out = layerfs(&home, &["home", "doctor", "--text", "--fail-on", "error"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    // an unknown word is a wrong command line
    let out = layerfs(&home, &["home", "doctor", "--fail-on", "sometimes"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("never|error|warning|not_checked"), "{err}");
    // a refusal stays 125, whatever the gate
    assert_eq!(
        layerfs(
            &home,
            &["project", "doctor", "shop/none", "--fail-on", "error"]
        )
        .status
        .code(),
        Some(125)
    );
    // the switch belongs to a doctor, not to every call (nor to a tree)
    for words in [
        &["store", "list", "--fail-on", "error"][..],
        &["store", "tree", "bad", "--fail-on", "error"],
    ] {
        assert_eq!(layerfs(&home, words).status.code(), Some(2), "{words:?}");
    }
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

#[test]
fn home_leftovers_and_home_prune_are_gone() {
    // spec v20: LayerFS removes leftovers itself; the two calls are gone
    // with no alias, and so is the name before them (R1)
    let home = home_path("gone");
    home::open(&home).unwrap();
    for words in [
        &["home", "leftovers"][..],
        &[
            "home",
            "leftovers",
            "--machine",
            layerfs_api::names::HOST_MACHINE,
        ],
        &["home", "prune", "native:image_tmp:x"],
        &["doctor", "fix", "native:image_tmp:x"],
    ] {
        let out = layerfs(&home, words);
        assert_eq!(out.status.code(), Some(2), "{words:?}: {out:?}");
    }
    let help = String::from_utf8(layerfs(&home, &["help", "home"]).stdout).unwrap();
    assert!(
        help.lines()
            .any(|l| l.split_whitespace().next() == Some("doctor")),
        "{help}"
    );
    assert!(
        !help.contains("leftovers") && !help.contains("home prune"),
        "{help}"
    );
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}
