//! Exhaustive SQLite compaction schema-table coverage test (#506 step 3).
//!
//! Parses every `CREATE [TEMP|TEMPORARY|UNLOGGED] TABLE` across
//! `sql/sqlite/schema/*.sql` (stripping SQL comments, ignoring string literals,
//! handling arbitrary whitespace/newlines, `IF NOT EXISTS`, quoted names, and
//! schema qualifiers), cross-checks `sqlite_schema` on freshly created Stores
//! (`Monolithic` + `Tables` and `GroupRowsIndexed` + `Tables`), rejects
//! duplicate entries, and verifies every classified `Action` matches
//! `copy_rule` / `KEPT_LOCATORS` in `src/backend/sqlite/compact/build.rs`.

use crate::support::Temp;
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePackLayout,
    SqlitePersistenceProfile,
};
use layerfs_storage::StoragePolicy;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Copied,
    Filtered,
    NotCopied(&'static str),
}

/// Every table across all SQLite schema scripts, matching `copy_rule` and
/// `KEPT_LOCATORS` in `src/backend/sqlite/compact/build.rs`.
const SQLITE_TABLES: &[(&str, Action)] = &[
    ("absorbed", Action::Filtered),
    (
        "binding_hint_block",
        Action::NotCopied("rebuilt as empty cache/hint table (Copy::Empty)"),
    ),
    ("branch", Action::Filtered),
    ("branch_retired", Action::Filtered),
    ("commit", Action::Filtered),
    ("commit_lineage", Action::Filtered),
    ("content_signature", Action::Filtered),
    ("file_digest", Action::Filtered),
    (
        "gc_dead",
        Action::NotCopied("transient dead-row set (Copy::Empty)"),
    ),
    ("gc_intent", Action::Filtered),
    (
        "gc_op",
        Action::NotCopied("transient compaction state (Copy::Empty)"),
    ),
    ("history_meta", Action::Copied),
    (
        "init_entry",
        Action::NotCopied("transient Init acquisition rows (Copy::Empty)"),
    ),
    (
        "init_host_file",
        Action::NotCopied("transient Init host-file rows (Copy::Empty)"),
    ),
    (
        "init_operation",
        Action::NotCopied("transient Init operation rows (Copy::Empty)"),
    ),
    ("inode_value_block", Action::Filtered),
    ("kept_node", Action::Copied),
    ("layer", Action::Filtered),
    ("layer_lineage", Action::Filtered),
    ("layer_stack", Action::Filtered),
    ("layer_stack_retired", Action::Filtered),
    (
        "merge_operation",
        Action::NotCopied("transient merge scratch metadata (Copy::Empty)"),
    ),
    (
        "merge_record",
        Action::NotCopied("transient merge scratch rows (Copy::Empty)"),
    ),
    ("object_location", Action::Filtered),
    ("pack", Action::Filtered),
    ("pack_unit", Action::Filtered),
    ("path_removed", Action::Filtered),
    ("project_epoch", Action::Filtered),
    ("reach", Action::Filtered),
    ("scope_allocator", Action::Copied),
    ("store_policy", Action::Copied),
    ("store_totals", Action::Copied),
];

/// Tokenizes SQL outside line comments (`--`), block comments (`/* ... */`),
/// and single-quoted string literals (`'...'` with `''` escapes).
fn sql_tokens(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '-' && chars.get(i + 1) == Some(&'-') {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
        } else if ch == '\'' {
            i += 1;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if ch == '"' {
            i += 1;
            let mut ident = String::new();
            while i < chars.len() {
                if chars[i] == '"' {
                    if chars.get(i + 1) == Some(&'"') {
                        ident.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    ident.push(chars[i]);
                    i += 1;
                }
            }
            tokens.push(format!("\"{ident}\""));
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push(chars[start..i].iter().collect());
        } else {
            tokens.push(ch.to_string());
            i += 1;
        }
    }
    tokens
}

fn unquote_ident(token: &str) -> &str {
    token
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(token)
}

fn parse_create_tables_from_sql(sql: &str) -> BTreeSet<String> {
    let tokens = sql_tokens(sql);
    let mut found = BTreeSet::new();
    let mut i = 0;
    while i < tokens.len() {
        if !tokens[i].eq_ignore_ascii_case("CREATE") {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if let Some(tok) = tokens.get(j) {
            if tok.eq_ignore_ascii_case("TEMP")
                || tok.eq_ignore_ascii_case("TEMPORARY")
                || tok.eq_ignore_ascii_case("UNLOGGED")
            {
                j += 1;
            }
        }
        if !tokens
            .get(j)
            .is_some_and(|t| t.eq_ignore_ascii_case("TABLE"))
        {
            i += 1;
            continue;
        }
        j += 1;
        if tokens.get(j).is_some_and(|t| t.eq_ignore_ascii_case("IF"))
            && tokens
                .get(j + 1)
                .is_some_and(|t| t.eq_ignore_ascii_case("NOT"))
            && tokens
                .get(j + 2)
                .is_some_and(|t| t.eq_ignore_ascii_case("EXISTS"))
        {
            j += 3;
        }
        let Some(first) = tokens.get(j) else {
            panic!("truncated CREATE TABLE statement");
        };
        let table = if tokens.get(j + 1).map(String::as_str) == Some(".") {
            let Some(second) = tokens.get(j + 2) else {
                panic!("truncated schema-qualified CREATE TABLE name after {first}");
            };
            j += 3;
            unquote_ident(second)
        } else {
            j += 1;
            unquote_ident(first)
        };
        assert!(!table.is_empty(), "empty CREATE TABLE name");
        found.insert(table.to_owned());
        i = j;
    }
    found
}

fn extract_create_tables(dir: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) != Some("sql") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        found.extend(parse_create_tables_from_sql(&text));
    }
    found
}

fn live_sqlite_tables(layout: SqlitePackLayout, tag: &str) -> BTreeSet<String> {
    let temp = Temp::new(tag);
    let path = temp.join("store.sqlite");
    let config = PersistenceConfig::sqlite(&path)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_pack_layout(layout)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let handles = SqliteHandles::create(
        config,
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: format!("schema-tables-{tag}").into_bytes(),
            cursor_key: [6; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    drop(handles);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_classified(actual: &BTreeSet<String>, label: &str) {
    let mut expected = BTreeSet::new();
    for (name, action) in SQLITE_TABLES {
        assert!(
            expected.insert((*name).to_owned()),
            "duplicate entry in SQLITE_TABLES: {name}"
        );
        if let Action::NotCopied(reason) = action {
            assert!(!reason.is_empty(), "NotCopied table {name} needs a reason");
        }
    }
    let unclassified: Vec<&String> = actual.difference(&expected).collect();
    let stale: Vec<&String> = expected.difference(actual).collect();
    assert!(
        unclassified.is_empty() && stale.is_empty(),
        "{label}: SQLite compaction table classification drifted; unclassified={unclassified:?}, stale={stale:?}"
    );
}

fn parse_quoted_strings(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            let mut s = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                s.push(c);
            }
            out.push(s);
        }
    }
    out
}

fn assert_actions_match_sqlite_compact() {
    let build_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/backend/sqlite/compact/build.rs");
    let source = std::fs::read_to_string(&build_path).unwrap();
    assert!(
        source.contains("INSERT INTO main.object_location"),
        "KEPT_LOCATORS in build.rs no longer writes main.object_location"
    );

    let fn_start = source
        .find("fn copy_rule(table: &str) -> Copy {")
        .expect("copy_rule missing from build.rs");
    let body = &source[fn_start..];
    let match_start = body.find("match table {").expect("match table missing");
    let arms_text = &body[match_start + "match table {".len()..];
    let wildcard_at = arms_text
        .find("_ =>")
        .expect("wildcard arm missing from copy_rule");
    let explicit_arms = &arms_text[..wildcard_at];

    // Strip line comments so quoted words in comments are never parsed as arms.
    let code: String = explicit_arms
        .lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");

    let mut rules: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut rest = code.as_str();
    while let Some(arrow) = rest.find("=>") {
        let pattern = rest[..arrow].trim();
        let after_arrow = rest[arrow + 2..].trim_start();
        let braced = after_arrow.starts_with('{');
        let after = if braced {
            after_arrow[1..].trim_start()
        } else {
            after_arrow
        };
        let (kind, end) = if after.starts_with("Copy::All") {
            ("All", after.find([',', ';', '}']).unwrap_or(after.len()))
        } else if after.starts_with("Copy::Where") {
            let mut depth = 0usize;
            let mut pos = 0usize;
            for (idx, ch) in after.char_indices() {
                if ch == '(' {
                    depth += 1;
                } else if ch == ')' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        pos = idx + 1;
                        break;
                    }
                }
            }
            ("Where", pos)
        } else if after.starts_with("Copy::Done") {
            ("Done", after.find([',', ';', '}']).unwrap_or(after.len()))
        } else if after.starts_with("Copy::Empty") {
            ("Empty", after.find([',', ';', '}']).unwrap_or(after.len()))
        } else {
            panic!("unrecognized copy_rule arm: {after:.40}");
        };
        for name in parse_quoted_strings(pattern) {
            assert!(
                rules.insert(name.clone(), kind).is_none(),
                "duplicate copy_rule arm for {name}"
            );
        }
        let mut tail = after[end..].trim_start();
        if braced {
            tail = tail.trim_start_matches(';').trim_start();
            tail = tail
                .strip_prefix('}')
                .expect("missing closing brace")
                .trim_start();
        }
        rest = tail.trim_start_matches(',');
    }

    for (name, action) in SQLITE_TABLES {
        if *name == "object_location" {
            assert_eq!(
                *action,
                Action::Filtered,
                "object_location is handled by KEPT_LOCATORS"
            );
            continue;
        }
        let rule = rules.get(*name).unwrap_or_else(|| {
            panic!("table {name} has no explicit arm in copy_rule (must not rely on _ =>)")
        });
        match action {
            Action::Copied => assert_eq!(*rule, "All", "table {name} expected Copy::All"),
            Action::Filtered => assert!(
                *rule == "Where" || *rule == "Done",
                "table {name} expected Copy::Where or Copy::Done, got {rule}"
            ),
            Action::NotCopied(_) => {
                assert_eq!(*rule, "Empty", "table {name} expected Copy::Empty")
            }
        }
    }
}

#[test]
fn sql_extractor_handles_comments_whitespace_temp_and_qualified_names() {
    let sql = r#"
        -- CREATE TABLE phantom_line (id INT);
        /* CREATE TABLE phantom_block (id INT); */
        SELECT 'CREATE TABLE phantom_literal (id INT); -- not a comment';
        SELECT 'escaped ''quote'' CREATE TABLE phantom_escaped (id INT);';
        CREATE  TABLE a (id INT);
        CREATE
        TABLE
        If Not Exists main."b" (id INT);
        CREATE TEMP TABLE c (id INT);
        CREATE TEMPORARY TABLE d (id INT);
        CREATE UNLOGGED TABLE e (id INT);
        create table f (id INT);
    "#;
    let parsed = parse_create_tables_from_sql(sql);
    let expected: BTreeSet<String> = ["a", "b", "c", "d", "e", "f"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(parsed, expected);
}

#[test]
fn every_sqlite_schema_table_has_a_compaction_classification() {
    let sql_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("sql/sqlite/schema");
    let from_sql = extract_create_tables(&sql_dir);
    assert_classified(&from_sql, "sql/sqlite/schema/*.sql");
    assert_actions_match_sqlite_compact();

    let live_units = live_sqlite_tables(SqlitePackLayout::GroupRowsIndexed, "schema-units");
    assert_classified(&live_units, "live GroupRowsIndexed+Tables");

    let mut live_mono = live_sqlite_tables(SqlitePackLayout::Monolithic, "schema-mono");
    assert!(
        !live_mono.contains("pack_unit"),
        "Monolithic layout must not create pack_unit"
    );
    live_mono.insert("pack_unit".to_owned());
    assert_classified(&live_mono, "live Monolithic+Tables");
}
