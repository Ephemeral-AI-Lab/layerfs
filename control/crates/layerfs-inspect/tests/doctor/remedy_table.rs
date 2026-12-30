//! The remedy table (layerfs-project#227 §2.4, D6): every `proven_by`
//! names a test that exists and is not `#[ignore]`d. The checker is also
//! run against a made-up table, since the real one may be empty.
use layerfs_inspect::doctor::remedy::{Proof, PROOFS};
use std::collections::HashMap;
use std::path::Path;

/// What is wrong with each proof of `proofs`, reading test files (paths
/// from the crate root) through `read`; empty when every proof names a
/// test function that exists and is not `#[ignore]`d.
fn unproven(proofs: &[Proof], read: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let mut problems = Vec::new();
    for proof in proofs {
        let Some((file, name)) = proof.test.split_once("::") else {
            problems.push(format!("{}: not <file>::<test>", proof.remedy));
            continue;
        };
        let Some(source) = read(file) else {
            problems.push(format!("{}: {file} is absent", proof.remedy));
            continue;
        };
        match attributes(&source, name) {
            None => problems.push(format!("{}: {file} has no fn {name}", proof.remedy)),
            Some(attributes) if attributes.iter().any(|line| ignores(line)) => {
                problems.push(format!("{}: {file} ignores fn {name}", proof.remedy))
            }
            Some(_) => {}
        }
    }
    problems
}

/// The attribute lines just above `fn <name>` in `source`, when it has
/// that function.
fn attributes<'a>(source: &'a str, name: &str) -> Option<Vec<&'a str>> {
    let lines: Vec<&str> = source.lines().collect();
    let at = lines.iter().position(|line| declares(line, name))?;
    let above = (lines[..at].iter().rev())
        .map(|line| line.trim())
        .take_while(|line| line.starts_with("#[") || line.starts_with("//"))
        .filter(|line| line.starts_with("#["));
    Some(above.collect())
}

/// Whether `line` declares `fn <name>` (and not a longer name).
fn declares(line: &str, name: &str) -> bool {
    let needle = format!("fn {name}");
    line.match_indices(&needle).any(|(at, _)| {
        let rest = &line[at + needle.len()..];
        let before = line[..at].chars().next_back();
        let ends = rest.starts_with('(') || rest.starts_with('<');
        ends && before.is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
    })
}

/// Whether an attribute line ignores the test (`#[ignore]`,
/// `#[ignore = ".."]`, `#[cfg_attr(.., ignore)]`).
fn ignores(line: &str) -> bool {
    line.starts_with("#[ignore") || (line.starts_with("#[cfg_attr") && line.contains("ignore"))
}

#[test]
fn every_proof_names_a_test_that_runs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |file: &str| {
        // The Windows test executable can run away from its build checkout.
        // Check the very same proof source from that build.
        #[cfg(windows)]
        if file == "tests/standalone/doctor_remedy_proofs.rs" {
            return Some(include_str!("../standalone/doctor_remedy_proofs.rs").to_owned());
        }
        std::fs::read_to_string(root.join(file)).ok()
    };
    let problems = unproven(PROOFS, &read);
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn checker_finds_absent_and_ignored_proofs() {
    let files = HashMap::from([(
        "tests/standalone/proofs.rs",
        "\
#[test]
fn settles() {}

/// Waits for a fix.
#[test]
#[ignore = \"not yet\"]
fn releases() {}

#[test]
#[cfg_attr(not(target_os = \"linux\"), ignore)]
fn linux_only() {}

#[test]
fn settles_twice() {}
",
    )]);
    let read = |file: &str| files.get(file).map(|text| (*text).to_owned());
    let proof = |remedy, test| Proof { remedy, test };
    let proofs = [
        proof("a", "tests/standalone/proofs.rs::settles"),
        proof("b", "tests/standalone/proofs.rs::releases"),
        proof("c", "tests/standalone/proofs.rs::gone"),
        proof("d", "tests/standalone/elsewhere.rs::settles"),
        proof("e", "tests/standalone/proofs.rs::linux_only"),
        proof("f", "settles"),
        proof("g", "tests/standalone/proofs.rs::settles_twice"),
        proof("h", "tests/standalone/proofs.rs::settle"),
    ];
    assert_eq!(
        unproven(&proofs, &read),
        [
            "b: tests/standalone/proofs.rs ignores fn releases",
            "c: tests/standalone/proofs.rs has no fn gone",
            "d: tests/standalone/elsewhere.rs is absent",
            "e: tests/standalone/proofs.rs ignores fn linux_only",
            "f: not <file>::<test>",
            "h: tests/standalone/proofs.rs has no fn settle",
        ]
    );
    assert!(unproven(&proofs[..1], &read).is_empty());
}
