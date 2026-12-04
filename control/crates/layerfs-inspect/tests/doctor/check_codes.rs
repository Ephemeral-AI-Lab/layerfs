//! The check codes in the doctor docs, the JS SDK skill and `calls.json`
//! come from `probe::CHECKS`, the one source (layerfs-project#227 §2.3):
//! the two pages list the same codes in the same order under their
//! `## Check codes` heading, and `calls.json` `doctor.checks` is the same
//! list.
use layerfs_home::json;
use layerfs_inspect::doctor::probe::CHECKS;
use layerfs_protocol::sdk::SdkValue;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../..");
const CATALOGUE: &str = "docs/architecture/control/doctor/checks.md";
const SKILL: &str = ".agents/skills/layerfs-js-sdk/references/methods/doctor.md";
const CALLS: &str = "core/docs/issues/call-surface-2-0/calls.json";

fn read(path: &str) -> String {
    let path = format!("{ROOT}/{path}");
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn codes() -> Vec<String> {
    CHECKS.iter().map(|check| check.code.to_owned()).collect()
}

/// The first cell of each table row under the page's `## Check codes`
/// heading, up to the next `## ` heading, when it is one code in
/// backticks.
fn page_codes(path: &str) -> Vec<String> {
    let text = read(path);
    let mut lines = text.lines();
    assert!(
        lines.any(|line| line.trim_end() == "## Check codes"),
        "{path}: no `## Check codes` heading"
    );
    (lines.take_while(|line| !line.starts_with("## ")))
        .filter_map(|line| {
            let cell = line.strip_prefix('|')?.split('|').next()?.trim();
            let code = cell.strip_prefix('`')?.strip_suffix('`')?;
            (!code.is_empty() && !code.contains('`')).then(|| code.to_owned())
        })
        .collect()
}

/// `doctor.checks` of `calls.json`: a list of codes (each a text, or an
/// entry with `check`), or a map of kind word to such a list, read in
/// order.
fn calls_codes() -> Vec<String> {
    let spec = json::parse(&read(CALLS)).unwrap_or_else(|error| panic!("{CALLS}: {error:?}"));
    let checks = (spec.get("doctor").and_then(|doctor| doctor.get("checks")))
        .unwrap_or_else(|| panic!("{CALLS}: no doctor.checks"));
    let entry = |item: &SdkValue| match item {
        SdkValue::Text(code) => code.clone(),
        other => (other.get_text("check"))
            .unwrap_or_else(|| panic!("{CALLS}: doctor.checks entry with no check: {other:?}"))
            .to_owned(),
    };
    let list = |value: &SdkValue| match value {
        SdkValue::List(items) => items.iter().map(entry).collect::<Vec<_>>(),
        other => panic!("{CALLS}: doctor.checks is not a list: {other:?}"),
    };
    match checks {
        SdkValue::Map(kinds) => kinds.iter().flat_map(|(_, value)| list(value)).collect(),
        other => list(other),
    }
}

/// Fails naming the codes each side has that the other lacks, or, when
/// the sets agree, the first place the order differs.
fn same(source: &str, found: &[String]) {
    let want = codes();
    let missing: Vec<&String> = want.iter().filter(|code| !found.contains(code)).collect();
    let extra: Vec<&String> = found.iter().filter(|code| !want.contains(code)).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{source}: codes of CHECKS it lacks: {missing:?}; codes it has that CHECKS lacks: {extra:?}"
    );
    let first = want.iter().zip(found).position(|(a, b)| a != b);
    assert!(
        first.is_none() && want.len() == found.len(),
        "{source}: not in CHECKS order (or a code repeated) from row {}: CHECKS has {:?}, it has {:?}",
        first.unwrap_or(want.len().min(found.len())) + 1,
        want.get(first.unwrap_or(0)),
        found.get(first.unwrap_or(0)),
    );
}

#[test]
fn the_codes_are_unique_and_named_for_their_kind() {
    let all = codes();
    for (at, check) in CHECKS.iter().enumerate() {
        assert!(
            !all[..at].contains(&all[at]),
            "{} is in CHECKS twice",
            check.code
        );
        let prefix = format!("{}.", check.kind.word());
        assert!(
            check.code.starts_with(&prefix) && check.code.len() > prefix.len(),
            "{} is not `{}<check>`",
            check.code,
            prefix
        );
        assert!(!check.statuses.is_empty(), "{} gives no status", check.code);
    }
}

#[test]
fn the_doctor_catalogue_lists_every_code_in_order() {
    same(CATALOGUE, &page_codes(CATALOGUE));
}

#[test]
fn the_js_sdk_skill_lists_every_code_in_order() {
    same(SKILL, &page_codes(SKILL));
}

#[test]
fn calls_json_doctor_checks_is_the_same_list() {
    same(CALLS, &calls_codes());
}
