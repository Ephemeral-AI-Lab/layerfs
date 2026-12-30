//! The call surface contract (2.0). The specification's rows are
//! `core/docs/issues/call-surface-2-0/calls.json`, read here at test time;
//! `tests/contract_pending.json` lists what this build has not done yet.
//! calls.json was frozen on 2026-11-19 and deliberately unfrozen by S1
//! (Ephemeral-AI-Lab/layerfs#896, version 24): the trees, `workspace.doctor`,
//! `backup.test_write`, the doctors' node answer and `--fail-on`.
//!
//! - Every call of calls.json is migrated (its table entry declares its
//!   forms, and they are the row's) or listed pending, never both and never
//!   neither; the table names no call the specification does not, unless
//!   pending lists it as an old name to be removed.
//! - One rule makes every answer: shaping each row's long example by the
//!   row's own keys gives exactly its long keys, and a short form inside
//!   its short keys, with no I/O.
//! - The codes, the fold of today's codes, the states and their companions
//!   and the progress event are the specification's.
//! - Unix checks all three pilot calls against their rows. Native Windows
//!   checks the shared Home state and refuses sections and log calls.
//!   Its smaller native table has its own signatures. Rows and answer
//!   examples of the full specification remain checked on both platforms.
//!
//! Every package has landed: [`PENDING_MUST_BE_EMPTY`] holds the pending
//! file empty.
use layerfs_api::{json, Asked, Call, Form, Kind, Paging, Part, Place, Section};
use layerfs_home::reply::outcome::{public_code, CODES, FOLDS};
use layerfs_home::reply::state::{Reason, State, WORDS};
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

/// The one switch, `true` since every package landed: nothing may be
/// pending: no unmigrated call, no old name, nothing not built, no
/// difference from calls.json.
const PENDING_MUST_BE_EMPTY: bool = true;

const SPEC: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../core/docs/issues/call-surface-2-0/calls.json"
);
const PENDING: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/calls/contract_pending.json"
);

fn read(path: &str) -> SdkValue {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    json::parse(&text).unwrap_or_else(|e| panic!("{path}: {e:?}"))
}

fn at<'a>(value: &'a SdkValue, key: &str) -> &'a SdkValue {
    value.get(key).unwrap_or(&SdkValue::Null)
}

fn list(value: &SdkValue) -> &[SdkValue] {
    match value {
        SdkValue::List(items) => items,
        _ => &[],
    }
}

fn fields(value: &SdkValue) -> &[(String, SdkValue)] {
    match value {
        SdkValue::Map(fields) => fields,
        _ => &[],
    }
}

fn keys(value: &SdkValue) -> Vec<&str> {
    fields(value)
        .iter()
        .map(|(name, _)| name.as_str())
        .collect()
}

fn texts(value: &SdkValue) -> Vec<String> {
    list(value)
        .iter()
        .map(|item| match item {
            SdkValue::Text(text) => text.clone(),
            other => panic!("not text: {other:?}"),
        })
        .collect()
}

/// Every row of calls.json, in its order.
fn rows(spec: &SdkValue) -> Vec<&SdkValue> {
    list(at(spec, "families"))
        .iter()
        .flat_map(|family| list(at(family, "calls")))
        .collect()
}

fn name(row: &SdkValue) -> &str {
    row.get_text("call").unwrap()
}

/// `key` as this build spells it: calls.json's word unless pending's
/// `spec_sync.renames` renames it for `call`.
fn renamed(pending: &SdkValue, call: &str, key: &str) -> String {
    let renames = at(at(at(pending, "spec_sync"), "renames"), call);
    renames.get_text(key).unwrap_or(key).to_owned()
}

fn spelled(pending: &SdkValue, call: &str, keys: &SdkValue) -> Vec<String> {
    (texts(keys).iter())
        .map(|key| renamed(pending, call, key))
        .collect()
}

fn leak(words: Vec<String>) -> &'static [&'static str] {
    let words: Vec<&'static str> = words
        .into_iter()
        .map(|word| &*Box::leak(word.into_boxed_str()))
        .collect();
    Box::leak(words.into_boxed_slice())
}

/// The form `{ short: { always, sometimes }, long }` declares, with `parts`.
fn form_of(short: &SdkValue, long: &SdkValue, parts: Vec<(&'static str, Part)>) -> &'static Form {
    let form = Form::of(
        leak(texts(at(short, "always"))),
        leak(texts(at(short, "sometimes"))),
        leak(texts(long)),
    )
    .parts(Box::leak(parts.into_boxed_slice()));
    Box::leak(Box::new(form))
}

/// A row's own form: its keys, and its items' keys when it has rows.
fn row_form(row: &SdkValue) -> &'static Form {
    let item = at(row, "item");
    let parts = match (item.get("long"), item.get_text("scalar")) {
        (Some(long), _) => vec![(
            "items",
            Part::Rows(form_of(at(item, "short"), long, vec![])),
        )],
        (None, Some(word)) => vec![("items", Part::Scalars(leak(vec![word.to_owned()])[0]))],
        (None, None) => vec![],
    };
    form_of(at(row, "short"), at(row, "long"), parts)
}

fn asked(detail: bool, with: &[&str]) -> Asked {
    Asked {
        detail,
        with: with.iter().map(|name| (*name).to_owned()).collect(),
    }
}

/// Null, false, or an empty text, list or map: never in a short form
/// under a `sometimes` key.
fn empty(value: &SdkValue) -> bool {
    match value {
        SdkValue::Null | SdkValue::Bool(false) => true,
        SdkValue::Text(text) => text.is_empty(),
        SdkValue::List(items) => items.is_empty(),
        SdkValue::Map(fields) => fields.is_empty(),
        _ => false,
    }
}

/// Checks one short map against its form: only short keys, every `always`
/// key the long form held a value for, no empty `sometimes` key.
fn check_short(what: &str, form: &Form, short: &SdkValue, long: &SdkValue) {
    for (key, value) in fields(short) {
        let key = key.as_str();
        assert!(
            form.always.contains(&key) || form.sometimes.contains(&key),
            "{what}: `{key}` is not a short key"
        );
        if form.sometimes.contains(&key) {
            assert!(!empty(value), "{what}: `{key}` is empty in the short form");
        }
    }
    for key in form.always {
        if *key != "ok" && at(long, key) != &SdkValue::Null {
            assert!(short.get(key).is_some(), "{what}: `{key}` is always there");
        }
    }
}

#[test]
fn every_call_is_migrated_or_pending_and_the_table_names_no_other() {
    let spec = read(SPEC);
    let pending = read(PENDING);
    let named: Vec<&str> = rows(&spec).into_iter().map(name).collect();
    assert_eq!(named.len(), 92);
    // The shared specification includes Unix-only routes. Keep its
    // cardinality check, and require the complete separate native table.
    #[cfg(windows)]
    let named: Vec<_> = crate::table::native::ROWS.iter().map(|r| r.0).collect();
    let waiting = texts(at(&pending, "calls"));
    for call in &named {
        let migrated = layerfs_api::find(call).is_some_and(|entry| entry.form.is_some());
        let listed = waiting.iter().any(|waits| waits == call);
        assert!(
            migrated || listed,
            "{call}: neither migrated (its entry declares no form) nor listed in \
             contract_pending.json"
        );
        assert!(
            !(migrated && listed),
            "{call} is migrated; take it out of contract_pending.json"
        );
    }
    for waits in &waiting {
        assert!(
            named.contains(&waits.as_str()),
            "contract_pending.json lists `{waits}`, which calls.json does not name"
        );
    }
    // the table: a call of the specification, or an old name on its way out
    let old = at(&pending, "old_names");
    for entry in layerfs_api::calls() {
        let call = entry.name();
        assert!(
            named.contains(&call.as_str()) || old.get(&call).is_some(),
            "the table holds `{call}`: calls.json does not name it and \
             contract_pending.json does not list it as an old name to be removed"
        );
        if !named.contains(&call.as_str()) {
            assert!(entry.form.is_none(), "{call}: an old name declares no form");
        }
    }
    for (gone, replacement) in fields(old) {
        assert!(
            layerfs_api::find(gone).is_some(),
            "`{gone}` left the table; take it out of contract_pending.json"
        );
        assert!(!named.contains(&gone.as_str()), "{gone}");
        let SdkValue::Text(replacement) = replacement else {
            panic!("{gone}: name the call that replaces it")
        };
        assert!(
            named.contains(&replacement.as_str()),
            "{gone}: {replacement}"
        );
    }
    // what a migrated call does not do yet, with the reason
    for (call, lines) in fields(at(&pending, "not_built")) {
        let migrated = layerfs_api::find(call).is_some_and(|entry| entry.form.is_some());
        assert!(
            named.contains(&call.as_str()) && migrated,
            "not_built names `{call}`, which is not a migrated call"
        );
        assert!(!list(lines).is_empty(), "{call}: not_built lists nothing");
    }
    if PENDING_MUST_BE_EMPTY {
        assert!(waiting.is_empty(), "still pending: {waiting:?}");
        assert!(fields(old).is_empty(), "old names remain: {:?}", keys(old));
        let left = at(&pending, "not_built");
        assert!(fields(left).is_empty(), "not built: {:?}", keys(left));
        for (what, ahead) in fields(at(&pending, "spec_sync")) {
            assert!(fields(ahead).is_empty(), "spec_sync.{what} is not empty");
        }
    }
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Name => "Name",
        Kind::Project => "Project",
        Kind::Text => "Text",
        Kind::Int => "Int",
        Kind::Bool => "Bool",
        Kind::Json => "Json",
        Kind::Image => "Image",
        Kind::Content => "Content",
        Kind::Size => "Size",
        Kind::Function => "Function",
    }
}

/// Checks a table entry's arguments against the row's `positionals` or
/// `options`: names, kinds and order; a positional's `optional`, an
/// option's `required`; `redact` and `shell` where the row says them.
fn check_args(
    pending: &SdkValue,
    call: &str,
    what: &str,
    args: &[layerfs_api::Arg],
    row: &SdkValue,
) {
    let want: Vec<String> = (list(at(row, what)).iter())
        .map(|arg| renamed(pending, call, arg.get_text("name").unwrap()))
        .collect();
    // a front end's function `on_progress` is the row's `progress`, not
    // one of its options
    let args: Vec<&layerfs_api::Arg> = (args.iter())
        .filter(|arg| arg.name != "on_progress")
        .collect();
    let have: Vec<&str> = args.iter().map(|arg| arg.name).collect();
    assert_eq!(have, want, "{call}: {what}");
    for (arg, said) in args.iter().zip(list(at(row, what))) {
        let spot = format!("{call} {}", arg.name);
        assert_eq!(Some(kind_word(arg.kind)), said.get_text("kind"), "{spot}");
        if what == "positionals" {
            let optional = at(said, "optional") == &SdkValue::Bool(true);
            assert_eq!(arg.optional, optional, "{spot}: optional");
        } else {
            let required = at(said, "required") == &SdkValue::Bool(true);
            assert_eq!(arg.required, required, "{spot}: required");
        }
        if let Some(SdkValue::Bool(redact)) = said.get("redact") {
            assert_eq!(arg.redacted(), *redact, "{spot}: redact");
        }
        let repeated = list(at(row, "repeat")).contains(&SdkValue::text(arg.name))
            || at(said, "repeat") == &SdkValue::Bool(true);
        assert_eq!(arg.repeat, repeated, "{spot}: repeat");
        if let Some(shell) = said.get("shell") {
            assert_eq!(
                arg.shell.map(SdkValue::text).unwrap_or_default(),
                *shell,
                "{spot}: shell"
            );
        }
    }
}

/// Checks a declared form against `{ short: { always, sometimes }, long }`.
fn check_form(
    pending: &SdkValue,
    call: &str,
    what: &str,
    form: &Form,
    short: &SdkValue,
    long: &SdkValue,
) {
    let spot = format!("{call}: {what}");
    assert_eq!(
        form.always,
        spelled(pending, call, at(short, "always")),
        "{spot} always"
    );
    assert_eq!(
        form.sometimes,
        spelled(pending, call, at(short, "sometimes")),
        "{spot} sometimes"
    );
    assert_eq!(form.long, spelled(pending, call, long), "{spot} long");
}

/// The form of the rows under `key` of `form`.
fn rows_of(form: &Form, key: &str) -> Option<&'static Form> {
    match form.part(key) {
        Some(Part::Rows(form)) => Some(form),
        _ => None,
    }
}

/// Checks one migrated entry against its row.
fn check_entry(pending: &SdkValue, entry: &Call, row: &SdkValue) {
    let call = entry.name();
    let form = entry.form.unwrap();
    assert_eq!(Some(entry.help), row.get_text("help"), "{call}: help");
    check_args(pending, &call, "positionals", entry.args, row);
    check_args(pending, &call, "options", entry.options, row);
    check_form(
        pending,
        &call,
        "result",
        form,
        at(row, "short"),
        at(row, "long"),
    );
    let item = at(row, "item");
    match (
        item.get("long"),
        item.get_text("scalar"),
        form.part("items"),
    ) {
        (Some(long), _, Some(Part::Rows(rows))) => {
            check_form(pending, &call, "item", rows, at(item, "short"), long)
        }
        (None, Some(word), Some(Part::Scalars(declared))) => assert_eq!(*declared, word, "{call}"),
        (None, None, None) => {}
        _ => panic!("{call}: its items are not the row's"),
    }
    assert_eq!(
        entry.paging.word(),
        row.get_text("paging"),
        "{call}: paging"
    );
    let flag = |key: &str| at(row, key) == &SdkValue::Bool(true);
    assert_eq!(entry.progress(), flag("progress"), "{call}: progress");
    assert_eq!(entry.quiet, flag("quiet"), "{call}: quiet");
    // the write class: every row says it, and the entry's is the row's
    assert_eq!(
        Some(&SdkValue::Bool(entry.writes)),
        row.get("writes"),
        "{call}: writes"
    );
    assert_eq!(
        Some(entry.profile.word()),
        row.get_text("profile"),
        "{call}: profile"
    );
    // what the shell reads from stdin, as the arguments say it
    let stdin = if (entry.args.iter().chain(entry.options)).any(|arg| arg.shell.is_some()) {
        Some("secret")
    } else if (entry.args.iter().chain(entry.options)).any(|arg| arg.kind == Kind::Content) {
        Some("content")
    } else if entry.args.iter().any(|arg| arg.kind == Kind::Json) {
        Some("json")
    } else {
        None
    };
    assert_eq!(stdin, row.get_text("stdin"), "{call}: stdin");
    // its sections: names in order, keys, and where a row's item takes them
    let with = at(row, "with");
    let declared: Vec<&str> = entry.with.iter().map(|section| section.name).collect();
    assert_eq!(declared, keys(with), "{call}: with");
    for section in entry.with {
        let said = at(with, section.name);
        let spot = format!("{call} --with {}", section.name);
        assert_eq!(section.keys, texts(at(said, "keys")), "{spot}: keys");
        match said.get_text("where") {
            Some("item") => assert_eq!(section.place, Place::Item, "{spot}"),
            // calls.json does not say whether a section answers under its
            // own name or flat at the top; the entry does
            _ => assert_ne!(section.place, Place::Item, "{spot}"),
        }
        if let Some(item) = said.get("item") {
            let rows = section.form.and_then(|form| rows_of(form, "items"));
            let rows = rows.unwrap_or_else(|| panic!("{spot}: its rows declare no form"));
            check_form(
                pending,
                &call,
                &spot,
                rows,
                at(item, "short"),
                at(item, "long"),
            );
        }
        if said.get("nodes").is_some() {
            check_nodes(pending, &call, section, at(said, "nodes"));
        }
    }
}

/// The node forms a tree section declares: every form reachable from the
/// section's, with the key that holds it, and the plain lists, with the
/// word that says what each string is.
#[derive(Default)]
struct Nodes {
    rows: Vec<(&'static str, &'static Form)>,
    scalars: Vec<(&'static str, &'static str)>,
}

fn nodes_of(form: &'static Form, found: &mut Nodes) {
    for (key, part) in form.parts {
        match part {
            Part::Rows(node) => {
                if !found
                    .rows
                    .iter()
                    .any(|(_, held)| std::ptr::eq(*held, *node))
                {
                    found.rows.push((key, node));
                    nodes_of(node, found);
                }
            }
            Part::Scalars(word) => {
                if !found.scalars.iter().any(|(held, _)| held == key) {
                    found.scalars.push((key, word));
                }
            }
        }
    }
}

/// Checks a tree section's nodes against the row's `nodes`, or against
/// pending's `spec_sync.nodes` while this build is ahead of calls.json. A
/// node is named by the word of its first `always` key (`machine`), or,
/// where the row names it so, by the key that holds it (`workspaces`).
fn check_nodes(pending: &SdkValue, call: &str, section: &Section, said: &SdkValue) {
    let mut nodes = Nodes::default();
    nodes_of(section.form.unwrap(), &mut nodes);
    let ahead = at(
        at(at(at(pending, "spec_sync"), "nodes"), call),
        section.name,
    );
    let matches = |node: &Form, want: &SdkValue| {
        node.always == texts(at(at(want, "short"), "always"))
            && node.sometimes == texts(at(at(want, "short"), "sometimes"))
            && node.long == texts(at(want, "long"))
    };
    if fields(ahead).is_empty() {
        let mut named = Vec::new();
        for (key, node) in &nodes.rows {
            let word = [node.always[0], *key]
                .into_iter()
                .find(|word| said.get(word).is_some())
                .unwrap_or_else(|| panic!("{call}: the row names no node `{key}`"));
            assert!(
                matches(node, at(said, word)),
                "{call} --with {}: node `{word}` is not the row's",
                section.name
            );
            named.push(word);
        }
        for (key, word) in &nodes.scalars {
            assert_eq!(
                at(said, key).get_text("scalar"),
                Some(*word),
                "{call} --with {}: `{key}`",
                section.name
            );
            named.push(*key);
        }
        for word in keys(said) {
            assert!(
                named.contains(&word),
                "{call} --with {}: the row's node `{word}` is not declared",
                section.name
            );
        }
        return;
    }
    let found: Vec<(&str, &Form)> = (nodes.rows.iter())
        .map(|(_, node)| (node.always[0], *node))
        .collect();
    let listed: Vec<&str> = found.iter().map(|(word, _)| *word).collect();
    assert_eq!(
        listed,
        keys(ahead),
        "{call}: spec_sync.nodes names the nodes"
    );
    let mut differs = false;
    for (word, node) in &found {
        let want = at(ahead, word);
        assert!(
            matches(node, want),
            "{call} --with {}: node `{word}` is not what spec_sync.nodes says: {node:?}",
            section.name
        );
        differs |= said.get(word).is_none_or(|row| !matches(node, row));
    }
    assert!(
        differs,
        "calls.json now says {call}'s `{}` nodes as built; take them out of spec_sync.nodes",
        section.name
    );
}

#[test]
fn a_migrated_entry_declares_what_its_row_says() {
    let spec = read(SPEC);
    let pending = read(PENDING);
    let mut migrated = Vec::new();
    for row in rows(&spec) {
        let Some(entry) = layerfs_api::find(name(row)).filter(|entry| entry.form.is_some()) else {
            continue;
        };
        // Compare identical entries in full and shared answer shapes
        // even when Windows accepts different arguments. Native-only
        // signatures, routes and private fields are checked in native_table.
        #[cfg(windows)]
        match name(row) {
            "branch.fork" | "commit.get" => {}
            call @ ("project.init" | "home.init" | "home.get" | "store.create") => {
                check_form(
                    &pending,
                    call,
                    "result",
                    entry.form.unwrap(),
                    at(row, "short"),
                    at(row, "long"),
                );
                migrated.push(entry.name());
                continue;
            }
            _ => continue,
        }
        check_entry(&pending, entry, row);
        migrated.push(entry.name());
    }
    #[cfg(windows)]
    assert_eq!(
        migrated,
        [
            "project.init",
            "branch.fork",
            "commit.get",
            "home.init",
            "home.get",
            "store.create"
        ]
    );
    #[cfg(unix)]
    assert!(
        ["home.get", "home.log", "home.clear_log"]
            .iter()
            .all(|pilot| migrated.iter().any(|call| call == pilot)),
        "{migrated:?}"
    );
    // a rename this build is ahead with is still a difference from calls.json
    for (call, renames) in fields(at(at(&pending, "spec_sync"), "renames")) {
        let row = rows(&spec).into_iter().find(|row| name(row) == call);
        let row = row.unwrap_or_else(|| panic!("spec_sync.renames: no row {call}"));
        let said: Vec<String> = (list(at(row, "options")).iter())
            .map(|option| option.get_text("name").unwrap().to_owned())
            .chain(texts(at(row, "long")))
            .chain(texts(at(at(row, "item"), "long")))
            .collect();
        for (old, _) in fields(renames) {
            assert!(
                said.contains(old),
                "calls.json no longer says `{old}` in {call}; take it out of spec_sync.renames"
            );
        }
    }
    // the global options are the specification's
    let globals = list(at(&spec, "global_options"));
    for name in [layerfs_api::DETAIL, layerfs_api::WITH, layerfs_api::CALLER] {
        assert!(globals
            .iter()
            .any(|option| option.get_text("name") == Some(name)));
    }
    let sections = texts(at(&spec, "with_values"));
    for entry in layerfs_api::calls() {
        for section in entry.with {
            assert!(
                sections.iter().any(|word| word == section.name),
                "{}",
                section.name
            );
        }
    }
}

#[test]
fn every_row_s_long_example_shapes_to_its_long_and_short_keys() {
    // one rule, no I/O: every row, migrated or not
    let spec = read(SPEC);
    let mut seen = 0;
    for row in rows(&spec) {
        let call = name(row);
        let form = row_form(row);
        let example = at(row, "examples").get_text("long").unwrap();
        let full = json::parse(example).unwrap_or_else(|e| panic!("{call}: {e:?}"));
        let long = layerfs_api::shape::shape(call, form, &[], full.clone(), &asked(true, &[]));
        assert_eq!(keys(&long), texts(at(row, "long")), "{call}: long keys");
        let short = layerfs_api::shape::shape(call, form, &[], full, &asked(false, &[]));
        check_short(call, form, &short, &long);
        if short.get("ok").is_some() {
            assert_eq!(
                json::print(&short),
                r#"{"ok":true}"#,
                "{call}: `ok` only alone"
            );
        }
        if let Some(rows) = form.item() {
            let item_long = texts(at(at(row, "item"), "long"));
            for (long, short) in list(at(&long, "items"))
                .iter()
                .zip(list(at(&short, "items")))
            {
                assert_eq!(keys(long), item_long, "{call}: an item's long keys");
                check_short(&format!("{call} item"), rows, short, long);
            }
            assert_eq!(
                list(at(&long, "items")).len(),
                list(at(&short, "items")).len(),
                "{call}: the short form keeps every item"
            );
            // the list shape
            assert!(
                form.long.starts_with(&["items", "next_cursor"]) || !paged(row),
                "{call}"
            );
        }
        // the row's own short examples stay inside its short keys
        let sections = at(row, "with");
        for example in texts(at(at(row, "examples"), "short")) {
            let start = example
                .find('{')
                .unwrap_or_else(|| panic!("{call}: {example}"));
            let said = json::parse(&example[start..]).unwrap_or_else(|e| panic!("{call}: {e:?}"));
            if said.get("error").is_some() {
                continue;
            }
            for key in keys(&said) {
                let short = form.always.contains(&key) || form.sometimes.contains(&key);
                let section = sections.get(key).is_some()
                    || (fields(sections).iter())
                        .any(|(_, section)| texts(at(section, "keys")).iter().any(|k| k == key));
                assert!(
                    short || section,
                    "{call}: its example has `{key}`: {example}"
                );
            }
        }
        seen += 1;
    }
    assert_eq!(seen, 92);
}

fn paged(row: &SdkValue) -> bool {
    row.get_text("paging").is_some()
}

#[test]
fn the_shaping_rules_hold_on_a_made_up_answer() {
    const ROW: Form = Form::of(
        &["name", "ready"],
        &["missing", "state"],
        &["name", "ready", "missing", "state", "size"],
    );
    const LIST: Form = Form::of(
        &["items"],
        &["next_cursor"],
        &["items", "next_cursor", "skipped"],
    )
    .parts(&[("items", Part::Rows(&ROW))]);
    let sections = [
        Section::item("stats", &["count"]),
        Section::own("extra", &["a", "b"]),
    ];
    let row = |name: &str, ready: bool, extra: &[(&str, SdkValue)]| {
        let mut fields = vec![
            ("name".to_owned(), SdkValue::text(name)),
            ("ready".to_owned(), SdkValue::Bool(ready)),
        ];
        fields.extend(
            extra
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone())),
        );
        SdkValue::Map(fields)
    };
    let full = || {
        SdkValue::map([
            (
                "items",
                SdkValue::List(vec![
                    // `count` is answered whether or not `stats` was asked for
                    row(
                        "a",
                        true,
                        &[
                            ("state", SdkValue::text("ready")),
                            ("count", SdkValue::Int(3)),
                        ],
                    ),
                    row(
                        "b",
                        false,
                        &[("missing", SdkValue::List(vec![SdkValue::text("docker")]))],
                    ),
                ]),
            ),
            ("skipped", SdkValue::Int(0)),
            ("extra", SdkValue::map([("a", SdkValue::Int(1))])),
        ])
    };
    let shape = |detail, with: &[&str]| {
        json::print(&layerfs_api::shape::shape(
            "test",
            &LIST,
            &sections,
            full(),
            &asked(detail, with),
        ))
    };
    // short: an `always` key stays when false, a `sometimes` key only when
    // it is news (a ready state is not), a section only when asked for
    assert_eq!(
        shape(false, &[]),
        r#"{"items":[{"name":"a","ready":true},{"name":"b","ready":false,"missing":["docker"]}]}"#
    );
    // long: every declared key, in order, null when absent
    assert_eq!(
        shape(true, &[]),
        concat!(
            r#"{"items":[{"name":"a","ready":true,"missing":null,"state":"ready","size":null},"#,
            r#"{"name":"b","ready":false,"missing":["docker"],"state":null,"size":null}],"#,
            r#""next_cursor":null,"skipped":0}"#
        )
    );
    // a section an item takes goes flat into each item; one of its own
    // answers under its name; the long form has both even when absent
    assert_eq!(
        shape(false, &["stats", "extra"]),
        concat!(
            r#"{"items":[{"name":"a","ready":true,"count":3},"#,
            r#"{"name":"b","ready":false,"missing":["docker"]}],"extra":{"a":1}}"#
        )
    );
    assert!(shape(true, &["stats", "extra"]).ends_with(r#""skipped":0,"extra":{"a":1,"b":null}}"#));
    assert!(shape(true, &["stats"]).contains(r#""size":null,"count":3}"#));
    // an answer with nothing to say is `{"ok":true}`, and `ok` leaves once
    // anything else is there
    const DONE: Form = Form::of(&["ok"], &["commit"], &["ok", "commit", "count"]);
    let done = |fields: SdkValue, detail| {
        json::print(&layerfs_api::shape::shape(
            "test",
            &DONE,
            &[],
            fields,
            &asked(detail, &[]),
        ))
    };
    assert_eq!(
        done(SdkValue::map([("count", SdkValue::Int(2))]), false),
        r#"{"ok":true}"#
    );
    assert_eq!(
        done(SdkValue::map([("commit", SdkValue::text("12d1"))]), false),
        r#"{"commit":"12d1"}"#
    );
    assert_eq!(
        done(SdkValue::map([("count", SdkValue::Int(2))]), true),
        r#"{"ok":true,"commit":null,"count":2}"#
    );
    // a row without `ok` answers nothing as `{}` (conformance R3 F9)
    const FILES: Form = Form::of(&[], &["roots"], &["roots", "count"]);
    let empty = SdkValue::map([("count", SdkValue::Int(0))]);
    let shaped = layerfs_api::shape::shape("test", &FILES, &[], empty, &asked(false, &[]));
    assert_eq!(json::print(&shaped), "{}");
}

/// `observed_at` in a records-only short form only beside `unknown` or when
/// `--with live` was asked (conformance R3 F3); the long form keeps it.
#[test]
fn observed_at_is_news_only_when_unknown_or_live() {
    const SEEN: Form = Form::of(&["state"], &["observed_at"], &["state", "observed_at"])
        .short_when(&[layerfs_api::dispatch::answer::form::OBSERVED]);
    let live = [Section::own("live", &["holders"])];
    let at = || SdkValue::text("2026-11-19T00:00:00Z");
    let answer = |state: &str, with: &[&str], detail| {
        let fields = SdkValue::map([("state", SdkValue::text(state)), ("observed_at", at())]);
        json::print(&layerfs_api::shape::shape(
            "test",
            &SEEN,
            &live,
            fields,
            &asked(detail, with),
        ))
    };
    assert_eq!(answer("ready", &[], false), r#"{"state":"ready"}"#);
    assert_eq!(answer("blocked", &[], false), r#"{"state":"blocked"}"#);
    assert_eq!(
        answer("unknown", &[], false),
        r#"{"state":"unknown","observed_at":"2026-11-19T00:00:00Z"}"#
    );
    assert!(answer("ready", &["live"], false).contains("observed_at"));
    assert!(answer("ready", &[], true).contains("observed_at"));
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "does not declare")]
fn a_key_the_form_does_not_declare_fails_loudly_in_a_debug_build() {
    const DONE: Form = Form::of(&["ok"], &[], &["ok"]);
    let stray = SdkValue::map([("surprise", SdkValue::Int(1))]);
    layerfs_api::shape::shape("test", &DONE, &[], stray, &asked(false, &[]));
}

#[test]
fn the_codes_and_their_fold_are_the_specification_s() {
    let spec = read(SPEC);
    let pending = read(PENDING);
    assert_eq!(CODES.to_vec(), texts(at(&spec, "refusal_codes")));
    let shape = at(&spec, "refusal_shape");
    assert_eq!(CODES.to_vec(), texts(at(shape, "error")));
    // today's codes fold as calls.json says, plus what this build is ahead with
    let said = at(shape, "today_codes");
    let ahead = at(at(&pending, "spec_sync"), "folds");
    let mut publics = keys(said);
    for public in keys(ahead) {
        if !publics.contains(&public) {
            publics.push(public);
        }
    }
    let folding: Vec<&str> = FOLDS.iter().map(|(public, _)| *public).collect();
    assert_eq!(folding.len(), publics.len(), "{folding:?} {publics:?}");
    for (public, folded) in FOLDS {
        assert!(CODES.contains(&public), "{public}");
        let mut want = texts(at(said, public));
        for extra in texts(at(ahead, public)) {
            assert!(
                !want.contains(&extra),
                "calls.json now folds `{extra}`; take it out of spec_sync.folds"
            );
            want.push(extra);
        }
        assert_eq!(folded.to_vec(), want, "{public}");
        for code in folded {
            assert!(!CODES.contains(code), "{code} is public");
            assert_eq!(public_code(code), public);
        }
    }
    for code in CODES {
        assert_eq!(public_code(code), code);
    }
    assert_eq!(public_code("NobodyRaisesThis"), "Failed");
    // the refusal's keys
    let long = texts(at(shape, "long"));
    assert_eq!(long, ["error", "message", "fix", "detail"]);
    let refusal = layerfs_home::reply::outcome::with_next(
        layerfs_home::reply::outcome::with_fix(
            layerfs_home::reply::outcome::refused("HeadMoved", "the head moved"),
            "layerfs branch get shop/api main",
        ),
        "commit",
        SdkValue::text("12d1c0ff"),
    );
    let refusal = layerfs_api::refusal::public(refusal);
    assert_eq!(
        json::print(&layerfs_api::refusal::value(&refusal, false)),
        concat!(
            r#"{"error":"Conflict","message":"the head moved","#,
            r#""fix":"layerfs branch get shop/api main","commit":"12d1c0ff"}"#
        )
    );
    assert_eq!(
        json::print(&layerfs_api::refusal::value(&refusal, true)),
        concat!(
            r#"{"error":"Conflict","message":"the head moved","#,
            r#""fix":"layerfs branch get shop/api main","commit":"12d1c0ff","#,
            r#""detail":{"code":"HeadMoved"}}"#
        )
    );
    let plain = layerfs_home::reply::outcome::refused("InvalidInput", "no");
    assert_eq!(
        json::print(&layerfs_api::refusal::value(&plain, false)),
        r#"{"error":"InvalidInput","message":"no"}"#
    );
    assert_eq!(
        keys(&layerfs_api::refusal::value(&plain, true)),
        long.iter().map(String::as_str).collect::<Vec<_>>()
    );
}

#[test]
fn a_call_that_never_ran_is_refused_in_the_form_asked() {
    use layerfs_api::dispatch::not_run;
    assert_eq!(
        not_run("Unavailable", "no thread for the call", false),
        r#"{"refused":{"error":"Unavailable","message":"no thread for the call"}}"#
    );
    assert_eq!(
        not_run("Unavailable", "no thread for the call", true),
        concat!(
            r#"{"refused":{"error":"Unavailable","message":"no thread for the call","#,
            r#""fix":null,"detail":null}}"#
        )
    );
}

#[test]
fn the_states_their_companions_and_the_progress_event_are_the_specification_s() {
    let spec = read(SPEC);
    assert_eq!(WORDS.to_vec(), texts(at(&spec, "states")));
    let companions = at(&spec, "state_companions");
    let reasons = at(at(at(companions, "broken"), "reason"), "one_of");
    let words: Vec<&str> = Reason::ALL.iter().map(|reason| reason.word()).collect();
    assert_eq!(words, texts(reasons));
    let blocker = State::broken(Reason::EngineDown, Some("open -a Docker"));
    let states = [
        State::Ready,
        State::Busy {
            name: "start".into(),
            phase: "boot".into(),
            started_ms: Some(1_794_993_419_000),
        },
        State::Stopped,
        blocker.blocks("machine", "dev").unwrap(),
        blocker.clone(),
        State::Unknown { observed_ms: None },
    ];
    for (state, word) in states.iter().zip(WORDS) {
        assert_eq!(state.word(), word);
        let written = state.write(SdkValue::map([("name", SdkValue::text("x"))]));
        // `name`, `state`, then exactly this state's companion keys
        let said = at(companions, word);
        assert_eq!(&keys(&written)[2..], keys(said), "{word}");
        for (key, rule) in fields(said) {
            let Some(inner) = rule.get("keys") else {
                continue;
            };
            let inner: Vec<String> = (texts(inner).into_iter())
                .map(|key| {
                    if key.starts_with('<') {
                        "machine".to_owned()
                    } else {
                        key
                    }
                })
                .collect();
            assert_eq!(keys(at(&written, key)), inner, "{word}.{key}");
        }
    }
    let busy = states[1].write(SdkValue::Map(Vec::new()));
    assert_eq!(
        json::print(&busy),
        r#"{"state":"busy","op":{"name":"start","phase":"boot","started_at":"2026-11-18T09:16:59Z"}}"#
    );
    // what needs a thing is blocked by the root of the block, never by a
    // thing that is itself blocked; a ready or unknown thing blocks nothing
    let below = states[3].blocks("store", "shop").unwrap();
    assert_eq!(
        json::print(&below.write(SdkValue::Map(Vec::new()))),
        r#"{"state":"blocked","blocked_by":{"machine":"dev","reason":"engine_down"}}"#
    );
    assert_eq!(
        State::Stopped.blocks("machine", "dev"),
        Some(State::blocked_by("machine", "dev", "stopped"))
    );
    assert!(State::Ready.blocks("machine", "dev").is_none());
    assert!(states[5].blocks("machine", "dev").is_none());
    // the progress event
    let mut seen = Vec::new();
    {
        let mut sink = |event: SdkValue| seen.push(event);
        let mut events = layerfs_home::reply::events::Events::new(&mut sink);
        events.phase("copy", Some(3), Some(10), Vec::new());
    }
    let event = at(&seen[0], "progress");
    assert_eq!(keys(event), texts(at(&spec, "progress_event")));
    assert_eq!(
        json::print(event),
        r#"{"phase":"copy","done":3,"total":10}"#
    );
}

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-contract-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, String> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|refusal| format!("{}: {}", refusal.code, refusal.message))
}

const DETAIL: (&str, SdkValue) = ("detail", SdkValue::Bool(true));

fn with(names: &[&str]) -> (&'static str, SdkValue) {
    let names = names.iter().map(|name| SdkValue::text(*name)).collect();
    ("with", SdkValue::List(names))
}

fn row<'a>(spec: &'a SdkValue, call: &str) -> &'a SdkValue {
    let row = rows(spec).into_iter().find(|row| name(row) == call);
    row.unwrap_or_else(|| panic!("no row {call}"))
}

/// Checks a real answer pair against the row: the long form has exactly
/// the long keys (and the nested maps the row's `nested` names theirs), the
/// short form only short keys, each with the long form's value.
fn check_answer(pending: &SdkValue, row: &SdkValue, short: &SdkValue, long: &SdkValue) {
    let call = name(row);
    assert_eq!(
        keys(long),
        spelled(pending, call, at(row, "long")),
        "{call}: long"
    );
    let form = layerfs_api::find(call).unwrap().form.unwrap();
    check_short(call, form, short, long);
    for (key, value) in fields(short) {
        if form.part(key).is_none() {
            assert_eq!(
                Some(value),
                long.get(key),
                "{call}: `{key}` differs between the forms"
            );
        }
    }
    for (key, nested) in fields(at(row, "nested")) {
        if let (Some(want), SdkValue::Map(_)) = (nested.get("long"), at(long, key)) {
            assert_eq!(keys(at(long, key)), texts(want), "{call}: `{key}`");
        }
    }
}

#[test]
fn home_get_answers_in_its_row_s_shape() {
    let spec = read(SPEC);
    let pending = read(PENDING);
    let said = row(&spec, "home.get");
    let home = tempdir("home-get");
    // no home yet
    let short = call(&home, "home.get", &[]).unwrap();
    let long = call(&home, "home.get", &[DETAIL]).unwrap();
    check_answer(&pending, said, &short, &long);
    assert_eq!(keys(&short), ["home", "state", "version", "reason", "fix"]);
    assert!(!home.exists());
    // a ready home
    call(&home, "home.init", &[]).unwrap();
    let short = call(&home, "home.get", &[]).unwrap();
    let long = call(&home, "home.get", &[DETAIL]).unwrap();
    check_answer(&pending, said, &short, &long);
    assert_eq!(keys(&short), ["home", "state", "version", "generation"]);
    assert_eq!(short.get_text("state"), Some("ready"));
    // a section answers only when asked for, in both forms
    assert!(long.get("tree").is_none() && long.get("platforms").is_none());
    call(&home, "store.create", &[("name", SdkValue::text("shop"))]).unwrap();
    #[cfg(unix)]
    check_home_tree(&home, &pending, said);
    #[cfg(windows)]
    {
        let short = call(&home, "home.get", &[]).unwrap();
        let long = call(&home, "home.get", &[DETAIL]).unwrap();
        check_answer(&pending, said, &short, &long);
        assert_eq!(short.get_text("state"), Some("ready"));
        check_no_home_sections(&home);
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(unix)]
fn check_home_tree(home: &Path, pending: &SdkValue, said: &SdkValue) {
    let short = call(home, "home.get", &[with(&["tree"])]).unwrap();
    let tree = at(&short, "tree");
    assert_eq!(keys(tree), texts(at(at(at(said, "with"), "tree"), "keys")));
    // The host and its ready sqlite Store have separate lists.
    let host = layerfs_home::names::HOST_MACHINE;
    let machine = (list(at(tree, "machines")).iter())
        .find(|machine| machine.get_text("machine") == Some(host))
        .unwrap_or_else(|| panic!("{tree:?}"));
    assert_eq!(machine.get_text("platform"), Some("host"));
    assert_eq!(
        machine.get_text("id"),
        Some(format!("machine:{host}").as_str())
    );
    assert!(machine.get("stores").is_none(), "{machine:?}");
    let stores = list(at(tree, "stores"));
    assert_eq!(stores.len(), 1);
    assert_eq!(stores[0].get_text("store"), Some("shop"));
    assert_eq!(stores[0].get_text("engine"), Some("sqlite"));
    assert_eq!(stores[0].get_text("machine"), Some(host));
    let long = call(home, "home.get", &[DETAIL, with(&["tree"])]).unwrap();
    let mut top = spelled(pending, "home.get", at(said, "long"));
    top.push("tree".to_owned());
    assert_eq!(keys(&long), top);
    let tree = at(&long, "tree");
    let machine = (list(at(tree, "machines")).iter())
        .find(|machine| machine.get_text("machine") == Some(layerfs_home::names::HOST_MACHINE))
        .unwrap();
    let entry = layerfs_api::find("home.get").unwrap();
    let nodes = entry.section("tree").unwrap().form.unwrap();
    assert_eq!(keys(tree), nodes.long);
    assert_eq!(keys(machine), rows_of(nodes, "machines").unwrap().long);
    let store = &list(at(tree, "stores"))[0];
    assert_eq!(keys(store), rows_of(nodes, "stores").unwrap().long);
    assert_eq!(store.get_text("engine"), Some("sqlite"));
    assert_eq!(store.get_text("state"), Some("ready"));
    // an undeclared section is refused before anything is read
    let refused = call(home, "home.get", &[with(&["live"])]).unwrap_err();
    assert_eq!(
        refused,
        "InvalidInput: home.get: `with` names `live`; this call takes platforms, tree"
    );
}

#[cfg(windows)]
fn check_no_home_sections(home: &Path) {
    assert!(layerfs_api::find("home.get").unwrap().with.is_empty());
    for section in ["tree", "platforms", "live"] {
        let expected = format!(
            "InvalidInput: home.get: `with` names `{section}`, and this call takes no section"
        );
        for args in [vec![with(&[section])], vec![DETAIL, with(&[section])]] {
            assert_eq!(call(home, "home.get", &args).unwrap_err(), expected);
        }
    }
}

#[cfg(windows)]
#[test]
fn home_get_refuses_sections_before_opening_a_home() {
    let home = tempdir("home-sections");
    check_no_home_sections(&home);
    assert!(!home.exists());
}

#[cfg(all(unix, feature = "machine"))]
#[test]
fn home_get_with_platforms_answers_its_rows_in_both_forms() {
    let spec = read(SPEC);
    let said = at(at(row(&spec, "home.get"), "with"), "platforms");
    let home = tempdir("home-platforms");
    let short = call(&home, "home.get", &[with(&["platforms"])]).unwrap();
    let long = call(&home, "home.get", &[DETAIL, with(&["platforms"])]).unwrap();
    assert!(!home.exists(), "the platforms need no home");
    let (short, long) = (at(&short, "platforms"), at(&long, "platforms"));
    assert_eq!(keys(long), texts(at(said, "keys")));
    assert_eq!(short.get("host"), long.get("host"));
    let rows = list(at(long, "items"));
    assert!(!rows.is_empty());
    assert_eq!(rows.len(), list(at(short, "items")).len());
    let item = at(said, "item");
    let always = texts(at(at(item, "short"), "always"));
    for (long, short) in rows.iter().zip(list(at(short, "items"))) {
        assert_eq!(keys(long), texts(at(item, "long")));
        // `ready` stays when false; `missing` only when something is
        let mut want = always.clone();
        if !list(at(long, "missing")).is_empty() {
            want.push("missing".to_owned());
        }
        assert_eq!(keys(short), want);
        for (key, nested) in fields(at(said, "nested")) {
            for inner in list(at(long, key)).iter().chain(Some(at(long, key))) {
                if let SdkValue::Map(_) = inner {
                    assert_eq!(keys(inner), texts(nested), "{key}");
                }
            }
        }
    }
}

#[cfg(windows)]
#[test]
fn home_log_calls_are_absent_from_the_native_table() {
    let home = tempdir("home-log");
    for name in ["home.log", "home.clear_log", "logs.list", "logs.reset"] {
        assert!(layerfs_api::find(name).is_none(), "{name}");
        let refused = call(&home, name, &[]).unwrap_err();
        assert_eq!(refused, format!("InvalidInput: no call named `{name}`"));
    }
    assert!(!home.exists());
}

#[cfg(unix)]
#[test]
fn home_log_and_clear_log_answer_in_their_rows_shapes() {
    let spec = read(SPEC);
    let pending = read(PENDING);
    let home = tempdir("home-log");
    call(&home, "home.init", &[]).unwrap();
    for store in ["a", "b", "c"] {
        call(&home, "store.create", &[("name", SdkValue::text(store))]).unwrap();
    }
    call(&home, "store.get", &[("store", SdkValue::text("nope"))]).unwrap_err();
    let said = row(&spec, "home.log");
    let short = call(&home, "home.log", &[]).unwrap();
    let long = call(&home, "home.log", &[DETAIL]).unwrap();
    check_answer(&pending, said, &short, &long);
    assert_eq!(keys(&short), ["items"], "the last page has no cursor");
    let item_long = spelled(&pending, "home.log", at(at(said, "item"), "long"));
    let rows = list(at(&long, "items"));
    // newest first: the refusal, the three creates, the init
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| keys(row) == item_long));
    let newest = &list(at(&short, "items"))[0];
    assert_eq!(
        keys(newest),
        ["call", "outcome", "logged_at", "caller", "error"],
        "{newest:?}"
    );
    assert_eq!(newest.get_text("call"), Some("store.get"));
    assert_eq!(newest.get_text("outcome"), Some("refused"));
    assert_eq!(newest.get_text("error"), Some("NotFound"));
    // a migrated call's row carries the word its answer names as
    // `outcome` (`store.create` answers `created`), never a record's `kind`
    let created = &list(at(&short, "items"))[1];
    assert_eq!(created.get_text("call"), Some("store.create"));
    assert_eq!(created.get_text("outcome"), Some("created"));
    // pages: `limit` and the cursor of the page before
    let limit = ("limit", SdkValue::Int(2));
    let created = ("call", SdkValue::text("store.create"));
    let first = call(&home, "home.log", &[created.clone(), limit.clone()]).unwrap();
    assert_eq!(keys(&first), ["items", "next_cursor"]);
    assert_eq!(list(at(&first, "items")).len(), 2);
    let cursor = ("cursor", at(&first, "next_cursor").clone());
    let second = call(&home, "home.log", &[cursor.clone(), limit.clone()]).unwrap();
    assert_eq!(
        keys(&second),
        ["items"],
        "the cursor carried the filter: {second:?}"
    );
    assert_eq!(list(at(&second, "items")).len(), 1);
    // a cursor answers the call and the filters that made it, and no other
    let other = ("call", SdkValue::text("store.get"));
    let refused = call(&home, "home.log", &[cursor.clone(), other]).unwrap_err();
    assert!(refused.starts_with("InvalidInput: "), "{refused}");
    let bad = ("cursor", SdkValue::text("not-a-cursor"));
    let refused = call(&home, "home.log", &[bad]).unwrap_err();
    assert!(refused.starts_with("InvalidInput: "), "{refused}");
    // neither call wrote a line, and clear_log answers its row
    let said = row(&spec, "home.clear_log");
    let long = call(&home, "home.clear_log", &[DETAIL]).unwrap();
    assert_eq!(
        json::print(&long),
        r#"{"ok":true,"outcome":"cleared","line_count":5}"#
    );
    let short = call(&home, "home.clear_log", &[]).unwrap();
    assert_eq!(json::print(&short), r#"{"ok":true}"#);
    let long = call(&home, "home.clear_log", &[DETAIL]).unwrap();
    check_answer(&pending, said, &short, &long);
    assert_eq!(long.get_int("line_count"), Some(0));
    // a cursor from before the clear is stale, not an empty page
    let refused = call(&home, "home.log", &[cursor]).unwrap_err();
    assert!(refused.contains("stale"), "{refused}");
    // the old names are gone
    for gone in ["logs.list", "logs.reset"] {
        let refused = call(&home, gone, &[]).unwrap_err();
        assert_eq!(refused, format!("InvalidInput: no call named `{gone}`"));
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_table_s_json_carries_each_migrated_entry_s_forms() {
    // what the Node and MCP front ends and the generators read
    let table = json::parse(&layerfs_api::table_json()).unwrap();
    let mut migrated = 0;
    for call in list(&table) {
        let name = format!(
            "{}.{}",
            call.get_text("family").unwrap(),
            call.get_text("call").unwrap()
        );
        let entry = layerfs_api::find(&name).unwrap();
        let Some(form) = entry.form else {
            assert!(call.get("form").is_none(), "{name}");
            continue;
        };
        migrated += 1;
        let said = at(call, "form");
        assert_eq!(
            form.always,
            texts(at(at(said, "short"), "always")),
            "{name}"
        );
        assert_eq!(
            form.sometimes,
            texts(at(at(said, "short"), "sometimes")),
            "{name}"
        );
        assert_eq!(form.long, texts(at(said, "long")), "{name}");
        let sections: Vec<&str> = entry.with.iter().map(|section| section.name).collect();
        assert_eq!(sections, keys(at(said, "with")), "{name}");
        assert_eq!(entry.paging.word(), said.get_text("paging"), "{name}");
        assert_eq!(
            Some(&SdkValue::Bool(entry.writes)),
            said.get("writes"),
            "{name}: writes"
        );
        assert_eq!(
            Some(entry.profile.word()),
            said.get_text("profile"),
            "{name}"
        );
        assert_eq!(
            entry.paging == Paging::None,
            at(said, "paging") == &SdkValue::Null
        );
    }
    // every call of calls.json that is not pending
    let pending = texts(at(&read(PENDING), "calls")).len();
    #[cfg(unix)]
    assert_eq!(migrated, rows(&read(SPEC)).len() - pending);
    #[cfg(windows)]
    {
        assert_eq!(pending, 0);
        assert_eq!(migrated, crate::table::native::ROWS.len());
    }
}

/// `store.upgrade` (#804, family N): its row in calls.json declares
/// `PROGRESS` and the answer the table entry gives, and `--with format` is
/// a section of `store get` (its own map) and of each `store list` item.
#[cfg(unix)]
#[test]
fn store_upgrade_and_the_format_section_are_the_specification_s() {
    let spec = read(SPEC);
    let said = row(&spec, "store.upgrade");
    let entry = layerfs_api::find("store.upgrade").unwrap();
    assert!(entry.progress());
    assert_eq!(at(said, "progress"), &SdkValue::Bool(true));
    assert_eq!(texts(at(at(said, "short"), "always")), ["outcome"]);
    assert_eq!(
        texts(at(said, "long")),
        [
            "outcome",
            "store",
            "engine",
            "format_before",
            "format_after",
            "steps",
            "warnings"
        ]
    );
    let names: Vec<&str> = entry.args.iter().map(|arg| arg.name).collect();
    assert_eq!(names, ["store"]);
    // in help order, right after compact
    let store: Vec<String> = layerfs_api::calls()
        .iter()
        .filter(|call| call.family == "store")
        .map(|call| call.call.to_owned())
        .collect();
    let compact = store.iter().position(|call| call == "compact").unwrap();
    assert_eq!(store[compact + 1], "upgrade");
    // its Unknown refusal carries the fix #804 §2 names
    let refusals = list(at(said, "refusals"));
    let fix = |code: &str| {
        (refusals.iter())
            .find(|refusal| refusal.get_text("error") == Some(code))
            .and_then(|refusal| refusal.get_text("fix"))
            .map(str::to_owned)
    };
    assert_eq!(
        fix("Unknown").as_deref(),
        Some("layerfs store upgrade <store>")
    );
    assert_eq!(fix("Unresolved"), None);
    // the format section
    assert!(texts(at(&spec, "with_values")).contains(&"format".to_owned()));
    let get = layerfs_api::find("store.get").unwrap();
    let section = get.with.iter().find(|s| s.name == "format").unwrap();
    assert_eq!(section.place, Place::Own);
    assert_eq!(section.keys, ["version", "latest", "status", "fix"]);
    let list_call = layerfs_api::find("store.list").unwrap();
    let section = list_call.with.iter().find(|s| s.name == "format").unwrap();
    assert_eq!(section.place, Place::Item);
    assert_eq!(section.keys, ["format"]);
    // a stopped call keeps the public Stopped code and its { phase, committed, where } detail
    let stopped = layerfs_api::refusal::public(layerfs_home::reply::outcome::stopped(
        Some("convert"),
        false,
        None,
    ));
    assert_eq!(stopped.code, "Stopped");
    assert_eq!(stopped.detail.get_text("phase"), Some("convert"));
    assert_eq!(
        stopped.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(stopped.detail.get("where"), Some(&SdkValue::Null));
}

#[test]
fn a_stopped_move_keeps_its_commit_and_the_settlement_failure_in_detail() {
    use layerfs_home::reply::outcome::{refused, stopped};
    use layerfs_store::admin::record::intent::with_settle;

    let stop = stopped(Some("retire"), true, Some("box"));
    let failure = refused("Busy", "record lock expired; nothing was changed");
    let answer = layerfs_api::refusal::public(with_settle(stop, Err(failure)));
    let short = layerfs_api::refusal::value(&answer, false);
    assert_eq!(short.get_text("error"), Some("Stopped"));
    assert!(short.get("detail").is_none());
    let message = short.get_text("message").unwrap();
    assert!(message.contains("record lock expired"));
    assert!(!message.contains("nothing was changed"));

    let long = layerfs_api::refusal::value(&answer, true);
    assert_eq!(long.get_text("error"), Some("Stopped"));
    let detail = at(&long, "detail");
    assert_eq!(detail.get_text("phase"), Some("retire"));
    assert_eq!(detail.get_text("where"), Some("box"));
    assert_eq!(detail.get("committed"), Some(&SdkValue::Bool(true)));
    let settle = at(detail, "settle");
    assert_eq!(settle.get_text("code"), Some("Busy"));
    assert_eq!(settle.get_text("message"), Some("record lock expired"));
}

/// `workspace.commit --detail`: a traced Commit's `timings` are in the long
/// form, as answered; the short form leaves them out.
#[test]
fn a_commit_s_timings_are_in_its_long_form_only() {
    let form = layerfs_api::find("workspace.commit").unwrap().form.unwrap();
    let full = layerfs_workspace::answers::committed(&SdkValue::map([
        ("kind", SdkValue::text("UpToDate")),
        ("timings", SdkValue::map([("total_us", SdkValue::Int(123))])),
    ]));
    let long = layerfs_api::shape::shape(
        "workspace.commit",
        form,
        &[],
        full.clone(),
        &asked(true, &[]),
    );
    assert_eq!(keys(&long).last(), Some(&"timings"), "{long:?}");
    assert!(
        json::print(&long).contains(r#""timings":{"total_us":123}"#),
        "{long:?}"
    );
    let short = layerfs_api::shape::shape("workspace.commit", form, &[], full, &asked(false, &[]));
    assert!(short.get("timings").is_none(), "{short:?}");
}

#[cfg(unix)]
/// S1 (Ephemeral-AI-Lab/layerfs#896): the doctors and trees calls.json
/// names are the table's, its check codes are the probes' one list, and
/// `--fail-on`, exit 1 and the `--full` that left two doctors are said as
/// built.
#[test]
fn the_doctors_trees_and_fail_on_are_the_specification_s() {
    let spec = read(SPEC);
    // 27: the global option `caller` and the Commit's caller (#1104);
    // 28: each row's write class and the new `home log` filters;
    // 29: the file writes' path guards `--create` and `--unchanged-since`;
    // 30: `commit list`'s `forked_from` and `commit diff`'s `no_text`;
    // 31: `file cp --from` and `--overwrite`, `file read`'s `size` always;
    // 32: `file glob`'s object rows and `--patterns`, `commit get`'s short
    // `root`, `file read --limit` past 2000 and `file grep -i`;
    // 33: `workspace exec` without `--stream` or output functions (#1274);
    // 34: `workspace.commit --detail` answers `timings` (layerfs-project#343);
    // 35: `workspace commit`'s `displaced` in the short form.
    // 36: lookup of a Workspace publication by caller attempt (#470).
    // 37: destructive Workspace unmount with a separate cleanup receipt.
    assert_eq!(spec.get_int("version"), Some(37));
    assert!(spec.get_text("unfrozen").is_some(), "the unfreeze is said");
    let doctor = at(&spec, "doctor");
    // the doctors and the trees: every one in the table, made by its run
    // function, and no other call of those names
    let mut doctors = texts(at(doctor, "calls"));
    let mut trees = texts(at(doctor, "trees"));
    let mut built: (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for entry in layerfs_api::calls() {
        let form = entry.form.unwrap_or_else(|| panic!("{}", entry.name()));
        match entry.call {
            "doctor" => built.0.push(entry.name()),
            "tree" => built.1.push(entry.name()),
            _ => continue,
        }
        // a doctor makes its answer; a tree is shaped by the node form
        // `home get --with tree` shows for its node
        assert_eq!(
            form.made,
            entry.call == "doctor",
            "{}: made by its run function",
            entry.name()
        );
        // a doctor's answer may hold each list of the kinds directly under
        // its node
        if entry.call == "doctor" {
            let word = match entry.family {
                "backup" => "bucket",
                family => family,
            };
            for list in texts(at(at(doctor, "children"), word)) {
                assert!(
                    form.long.contains(&list.as_str()),
                    "{}: {list}",
                    entry.name()
                );
            }
        }
    }
    for list in [&mut doctors, &mut trees, &mut built.0, &mut built.1] {
        list.sort();
    }
    assert_eq!(doctors, built.0);
    assert_eq!(trees, built.1);
    // the check codes: exactly the probes' one list, in its order
    let codes: Vec<&str> = (layerfs_inspect::doctor::probe::CHECKS.iter())
        .map(|check| check.code)
        .collect();
    assert_eq!(texts(at(doctor, "checks")), codes);
    let kinds: Vec<&str> = layerfs_api::NodeKind::ALL
        .iter()
        .map(|k| k.word())
        .collect();
    assert_eq!(texts(at(doctor, "kinds")), kinds);
    for kind in layerfs_api::NodeKind::ALL {
        let lists: Vec<&str> = kind.children().iter().map(|child| child.list()).collect();
        assert_eq!(
            texts(at(at(doctor, "children"), kind.word())),
            lists,
            "{}",
            kind.word()
        );
    }
    let statuses: Vec<&str> = (layerfs_api::Status::WORST_FIRST.iter())
        .map(|status| status.word())
        .collect();
    assert_eq!(texts(at(doctor, "worst_first")), statuses);
    // `--fail-on`: its words, its global option and its exit code
    let words: Vec<&str> = layerfs_api::FailOn::ALL.iter().map(|f| f.word()).collect();
    assert_eq!(texts(at(doctor, "fail_on")), words);
    assert!(list(at(&spec, "global_options"))
        .iter()
        .any(|option| option.get_text("name") == Some("fail_on")));
    assert_eq!(
        keys(at(&spec, "exit_codes")),
        ["0", "1", "2", "125", "130", "command"]
    );
    // `--full` left project.doctor and backup.doctor with no alias; the
    // other doctors and the trees take it
    for name in ["project.doctor", "backup.doctor"] {
        let entry = layerfs_api::find(name).unwrap();
        assert!(entry.arg("full").is_none(), "{name}");
        let said = row(&spec, name);
        assert!(list(at(said, "options")).is_empty(), "{name}");
        assert!(
            list(at(said, "dropped"))
                .iter()
                .any(|gone| gone.get_text("today") == Some("--full")),
            "{name}"
        );
    }
    for name in [
        "home.doctor",
        "machine.doctor",
        "store.doctor",
        "sandbox.doctor",
        "machine.tree",
        "sandbox.tree",
        "store.tree",
    ] {
        let full = layerfs_api::find(name).unwrap().arg("full");
        assert_eq!(full.map(|arg| arg.kind), Some(Kind::Bool), "{name}");
    }
}
