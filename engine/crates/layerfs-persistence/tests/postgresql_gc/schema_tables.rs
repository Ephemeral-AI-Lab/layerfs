//! Exhaustive PostgreSQL compaction schema-table coverage test (#506 step 3).
//!
//! Parses every `CREATE [TEMP|TEMPORARY|UNLOGGED] TABLE` across all `*.sql`
//! files in `sql/postgresql/schema/` (stripping SQL comments, ignoring string
//! literals, handling arbitrary whitespace/newlines, `IF NOT EXISTS`, quoted
//! names, and schema qualifiers), rejects duplicate entries, verifies every
//! classified `Action` matches `src/backend/postgresql/compact/{build,swap,cleanup}.rs`
//! and `ON DELETE CASCADE` foreign keys in the schema SQL, and cross-checks
//! `information_schema.tables` when `LAYERFS_TEST_POSTGRES_URL` is set.

use crate::support::pg::{catalog, url, Schema};
use layerfs_persistence::PostgresHandles;
use layerfs_storage::StoragePolicy;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Copied,
    Filtered,
    NotCopied(&'static str),
}

/// Every table across the PostgreSQL schema scripts, matching
/// `src/backend/postgresql/compact/{build,swap,cleanup,run}.rs` and
/// `sql/postgresql/schema/gc.sql` cascades.
const POSTGRES_TABLES: &[(&str, Action)] = &[
    ("absorbed", Action::Filtered),
    (
        "binding_hint_block",
        Action::NotCopied("cleared in cleanup.rs (DELETE FROM binding_hint_block)"),
    ),
    ("branch", Action::Filtered),
    (
        "branch_retired",
        Action::Filtered, // deleted via ON DELETE CASCADE from branch
    ),
    ("commit", Action::Filtered),
    ("commit_lineage", Action::Filtered),
    ("content_signature", Action::Filtered),
    ("file_digest", Action::Filtered),
    (
        "gc_dead",
        Action::NotCopied("transient dead-row set cleared in cleanup.rs"),
    ),
    (
        "gc_intent",
        Action::NotCopied("active GC coordination; non-done compaction intents deleted in settle"),
    ),
    (
        "gc_op",
        Action::NotCopied("active compaction state updated across phases and deleted at end"),
    ),
    (
        "history_meta",
        Action::NotCopied("kept in place; catalog_incarnation bumped on swap"),
    ),
    (
        "init_entry",
        Action::NotCopied("Init acquisition working rows; orphaned rows pruned in run.rs"),
    ),
    (
        "init_host_file",
        Action::NotCopied("Init acquisition working rows, not rebuilt"),
    ),
    (
        "init_operation",
        Action::NotCopied("Init acquisition state checked empty in run.rs, not rebuilt"),
    ),
    (
        "inode_value_block",
        Action::NotCopied("kept in place; not rewritten or filtered by PostgreSQL compaction"),
    ),
    (
        "kept_node",
        Action::NotCopied("transient mark closure cleared in cleanup.rs"),
    ),
    ("layer", Action::Filtered),
    ("layer_lineage", Action::Filtered),
    ("layer_stack", Action::Filtered),
    (
        "layer_stack_retired",
        Action::Filtered, // deleted via ON DELETE CASCADE from layer_stack
    ),
    ("object_location", Action::Copied),
    ("pack", Action::Copied),
    (
        "path_removed",
        Action::Filtered, // deleted via ON DELETE CASCADE from layer_stack
    ),
    (
        "project_epoch",
        Action::Filtered, // deleted via ON DELETE CASCADE from layer_stack
    ),
    ("reach", Action::Filtered),
    (
        "scope_allocator",
        Action::NotCopied("kept in place; monotonic allocator never shrinks"),
    ),
    (
        "store_lane",
        Action::NotCopied("kept in place; single writer coordination row"),
    ),
    (
        "store_policy",
        Action::NotCopied("kept in place; immutable policy and monotonic counters"),
    ),
    (
        "store_totals",
        Action::NotCopied("kept in place; updated in cleanup.rs with reclaimed totals"),
    ),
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
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("sql"))
        .collect();
    paths.sort();
    for path in paths {
        let text = std::fs::read_to_string(&path).unwrap();
        found.extend(parse_create_tables_from_sql(&text));
    }
    found
}

fn parse_cascade_parents(sql_dir: &Path) -> BTreeMap<String, Vec<String>> {
    let mut parents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in std::fs::read_dir(sql_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) != Some("sql") {
            continue;
        }
        let tokens = sql_tokens(&std::fs::read_to_string(&path).unwrap());
        let mut current_table: Option<String> = None;
        let mut i = 0;
        while i < tokens.len() {
            if tokens[i].eq_ignore_ascii_case("CREATE")
                && tokens
                    .get(i + 1)
                    .is_some_and(|t| t.eq_ignore_ascii_case("TABLE"))
            {
                if let Some(name) = tokens.get(i + 2) {
                    current_table = Some(unquote_ident(name).to_owned());
                }
            }
            if tokens[i].eq_ignore_ascii_case("REFERENCES") {
                if let (Some(table), Some(parent)) = (&current_table, tokens.get(i + 1)) {
                    let window = &tokens[i + 1..(i + 12).min(tokens.len())];
                    let has_cascade = window.windows(3).any(|w| {
                        w[0].eq_ignore_ascii_case("ON")
                            && w[1].eq_ignore_ascii_case("DELETE")
                            && w[2].eq_ignore_ascii_case("CASCADE")
                    });
                    if has_cascade {
                        parents
                            .entry(table.clone())
                            .or_default()
                            .push(unquote_ident(parent).to_owned());
                    }
                }
            }
            i += 1;
        }
    }
    parents
}

fn parse_scratch_tables(source: &str, marker: &str) -> BTreeSet<String> {
    let start = source
        .find(marker)
        .unwrap_or_else(|| panic!("missing marker `{marker}`"));
    let slice = &source[start + marker.len()..];
    let end = slice.find(']').expect("missing closing bracket");
    let mut names = BTreeSet::new();
    let mut chars = slice[..end].chars();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            let mut s = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                s.push(c);
            }
            names.insert(s);
        }
    }
    names
}

fn assert_classified(actual: &BTreeSet<String>, label: &str) {
    let mut expected = BTreeSet::new();
    for (name, action) in POSTGRES_TABLES {
        assert!(
            expected.insert((*name).to_owned()),
            "duplicate entry in POSTGRES_TABLES: {name}"
        );
        if let Action::NotCopied(reason) = action {
            assert!(!reason.is_empty(), "NotCopied table {name} needs a reason");
        }
    }
    let unclassified: Vec<&String> = actual.difference(&expected).collect();
    let stale: Vec<&String> = expected.difference(actual).collect();
    assert!(
        unclassified.is_empty() && stale.is_empty(),
        "{label}: PostgreSQL compaction table classification drifted; unclassified={unclassified:?}, stale={stale:?}"
    );
}

fn assert_actions_match_postgresql_compact(sql_dir: &Path) {
    let compact_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/backend/postgresql/compact");
    let build_src = std::fs::read_to_string(compact_dir.join("build.rs")).unwrap();
    let swap_src = std::fs::read_to_string(compact_dir.join("swap.rs")).unwrap();
    let cleanup_src = std::fs::read_to_string(compact_dir.join("cleanup.rs")).unwrap();

    let built = parse_scratch_tables(&build_src, "for table in [");
    let swapped = parse_scratch_tables(&swap_src, "for table in [");
    assert_eq!(built, swapped, "build.rs and swap.rs table lists diverged");

    let cascades = parse_cascade_parents(sql_dir);
    let actions: BTreeMap<&str, Action> = POSTGRES_TABLES.iter().copied().collect();

    for (name, action) in POSTGRES_TABLES {
        let delete_plain = format!("DELETE FROM {{schema}}.{name}");
        let delete_quoted = format!("DELETE FROM {{schema}}.\\\"{name}\\\"");
        let deleted_in_cleanup =
            cleanup_src.contains(&delete_plain) || cleanup_src.contains(&delete_quoted);

        match action {
            Action::Copied => assert!(
                built.contains(*name) && swapped.contains(*name),
                "Copied table {name} missing from build.rs/swap.rs scratch table list"
            ),
            Action::Filtered => {
                assert!(
                    !built.contains(*name),
                    "Filtered table {name} should not be in scratch build list"
                );
                let cascaded_from_filtered = cascades.get(*name).is_some_and(|parents| {
                    parents.iter().any(|parent| {
                        matches!(actions.get(parent.as_str()), Some(Action::Filtered))
                    })
                });
                assert!(
                    deleted_in_cleanup || cascaded_from_filtered,
                    "Filtered table {name} has neither a DELETE FROM in cleanup.rs nor an ON DELETE CASCADE from a Filtered parent"
                );
            }
            Action::NotCopied(_) => {
                assert!(
                    !built.contains(*name) && !swapped.contains(*name),
                    "NotCopied table {name} must not be rebuilt/swapped as a scratch table"
                );
            }
        }
    }
}

#[test]
fn sql_extractor_handles_comments_whitespace_temp_and_qualified_names() {
    let sql = r#"
        -- CREATE TABLE phantom_line (id INT);
        /* CREATE UNLOGGED TABLE phantom_block (id INT); */
        SELECT 'CREATE TABLE phantom_literal (id INT); -- not a comment';
        SELECT 'escaped ''quote'' CREATE TABLE phantom_escaped (id INT);';
        CREATE  TABLE a (id INT);
        CREATE
        TABLE
        If Not Exists public."b" (id INT);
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
fn every_postgresql_schema_table_has_a_compaction_classification() {
    let sql_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("sql/postgresql/schema");
    let from_sql = extract_create_tables(&sql_dir);
    assert_classified(&from_sql, "sql/postgresql/schema/*.sql");
    assert_actions_match_postgresql_compact(&sql_dir);

    let Some(pg_url) = url() else { return };
    let schema = Schema::new(pg_url, "schema_tables");
    let binding = format!("schema-tables-pg-{}", std::process::id()).into_bytes();
    let handles = PostgresHandles::create(
        &schema.selection(),
        StoragePolicy::frozen_default(),
        &catalog(&binding, [7; 32], 1),
    )
    .unwrap();
    drop(handles);
    let mut admin = schema.admin();
    let live: BTreeSet<String> = admin
        .query(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = $1 AND table_type = 'BASE TABLE' ORDER BY table_name",
            &[&schema.name],
        )
        .unwrap()
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect();
    assert_classified(&live, "live information_schema.tables");
}
