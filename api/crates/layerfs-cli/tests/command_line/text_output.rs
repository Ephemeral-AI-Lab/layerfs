//! Tests for terminal front-end rendering and suggestions (A1-A4).
use layerfs_protocol::sdk::SdkValue;

#[test]
fn format_size_human_units() {
    assert_eq!(layerfs_cli::output::format_size(0), "0 B");
    assert_eq!(layerfs_cli::output::format_size(500), "500 B");
    assert_eq!(layerfs_cli::output::format_size(1023), "1023 B");
    assert_eq!(layerfs_cli::output::format_size(1024), "1 KiB");
    assert_eq!(layerfs_cli::output::format_size(1536), "1.5 KiB");
    assert_eq!(layerfs_cli::output::format_size(1048576), "1 MiB");
    assert_eq!(layerfs_cli::output::format_size(5242880), "5 MiB");
    assert_eq!(layerfs_cli::output::format_size(1073741824), "1 GiB");
    assert_eq!(layerfs_cli::output::format_size(2147483648), "2 GiB");
}

#[test]
fn format_field_renders_matching_keys() {
    let s = SdkValue::Int(1048576);
    assert_eq!(layerfs_cli::output::format_field("size", &s), "1 MiB");
    assert_eq!(layerfs_cli::output::format_field("bytes", &s), "1 MiB");
    assert_eq!(
        layerfs_cli::output::format_field("stdout_bytes", &s),
        "1 MiB"
    );

    // Other integer fields remain raw
    let other = SdkValue::Int(12345);
    assert_eq!(layerfs_cli::output::format_field("inode", &other), "12345");
    assert_eq!(layerfs_cli::output::format_field("step", &other), "12345");
}

/// The terminal progress line counts steps as plain numbers and only a
/// phase that moves bytes in byte units (conformance R4 F8).
#[test]
fn progress_counts_steps_and_bytes_apart() {
    use layerfs_cli::output::progress_line;
    assert_eq!(
        progress_line("stores", Some(2), Some(4), 1.0),
        "phase: stores  2/4"
    );
    assert_eq!(
        progress_line("start", Some(0), Some(1), 0.0),
        "phase: start  0/1"
    );
    assert_eq!(progress_line("lock", None, None, 0.0), "phase: lock");
    assert_eq!(
        progress_line("upload", Some(2048), Some(4096), 0.1),
        "phase: upload  2 KiB/4 KiB  50%"
    );
    assert!(progress_line("send", Some(2048), None, 2.0).ends_with("/s)"));
    // project.export's bytes written, and a Store move's hashing verify
    // (RF re-check N-C)
    assert_eq!(
        progress_line("export", Some(119032), None, 0.1),
        "phase: export  116.2 KiB"
    );
    assert_eq!(
        progress_line("finalize", Some(8), None, 0.1),
        "phase: finalize  8 B"
    );
    assert_eq!(
        progress_line("verify", Some(4096), Some(4096), 0.1),
        "phase: verify  4 KiB/4 KiB  100%"
    );
    // a doctor's Full-check data phase counts objects, not bytes
    assert_eq!(
        progress_line("data", Some(3), Some(3), 0.1),
        "phase: data  3/3"
    );
}

/// H2: a byte phase with a known total shows the share done, and the time
/// left once the rate is measured over at least 1 s; an unknown or zero
/// total and a counted phase keep the plain line.
#[test]
fn progress_line_shows_share_and_time_left_for_known_byte_totals() {
    use layerfs_cli::output::progress_line;
    const MIB: i64 = 1 << 20;
    // nothing done: the share, no rate yet
    assert_eq!(
        progress_line("send", Some(0), Some(512 * MIB), 2.0),
        "phase: send  0 B/512 MiB  0%"
    );
    // part done, rate measured over 3 s: 392 MiB at 40 MiB/s is 9.8 s
    assert_eq!(
        progress_line("send", Some(120 * MIB), Some(512 * MIB), 3.0),
        "phase: send  120 MiB/512 MiB  23%  (40 MiB/s, ~10s left)"
    );
    // a rate measured over less than 1 s shows no time left
    assert_eq!(
        progress_line("send", Some(120 * MIB), Some(512 * MIB), 0.75),
        "phase: send  120 MiB/512 MiB  23%  (160 MiB/s)"
    );
    // all done
    assert_eq!(
        progress_line("upload", Some(512 * MIB), Some(512 * MIB), 4.0),
        "phase: upload  512 MiB/512 MiB  100%  (128 MiB/s, ~0s left)"
    );
    // done beyond an estimated total (an export's hard link): capped
    assert_eq!(
        progress_line("export", Some(600), Some(500), 2.0),
        "phase: export  600 B/500 B  100%  (300 B/s, ~0s left)"
    );
    // minutes, then hours and minutes, rounded down
    assert_eq!(
        progress_line("send", Some(MIB), Some(100 * MIB), 1.0),
        "phase: send  1 MiB/100 MiB  1%  (1 MiB/s, ~1m left)"
    );
    assert_eq!(
        progress_line("send", Some(MIB), Some(8000 * MIB), 1.0),
        "phase: send  1 MiB/7.8 GiB  0%  (1 MiB/s, ~2h13m left)"
    );
    // an unknown or zero total keeps today's line
    assert_eq!(
        progress_line("send", Some(2048), None, 2.0),
        "phase: send  2 KiB  (1 KiB/s)"
    );
    assert_eq!(
        progress_line("send", Some(0), Some(0), 2.0),
        "phase: send  0 B/0 B"
    );
    // a counted phase never shows a share or a time
    assert_eq!(
        progress_line("stores", Some(2), Some(4), 3.0),
        "phase: stores  2/4"
    );
}

/// The rate (and so the time left) is measured from the first event of
/// the phase it is shown for: a call with several byte phases (`store.move`
/// send then verify, `backup.create` snapshot, hash, upload) starts the
/// clock again at each phase change, so time spent in an earlier phase does
/// not slow the later one's rate (spec H2 follow-up).
#[test]
fn progress_rate_starts_again_at_each_phase() {
    use layerfs_cli::output::{progress_line, PhaseClock};
    use std::time::{Duration, Instant};
    const MIB: i64 = 1 << 20;
    let t0 = Instant::now();
    let at = |seconds: u64| t0 + Duration::from_secs(seconds);
    let mut clock = PhaseClock::default();
    assert_eq!(clock.elapsed("send", at(0)), 0.0);
    assert_eq!(clock.elapsed("send", at(10)), 10.0);
    // `verify` starts 10 s into the call: its own clock starts at 0
    assert_eq!(clock.elapsed("verify", at(10)), 0.0);
    let elapsed = clock.elapsed("verify", at(12));
    assert_eq!(elapsed, 2.0);
    assert_eq!(
        progress_line("verify", Some(80 * MIB), Some(160 * MIB), elapsed),
        "phase: verify  80 MiB/160 MiB  50%  (40 MiB/s, ~2s left)"
    );
    // the same phase again after another one is a new phase start
    assert_eq!(clock.elapsed("send", at(20)), 0.0);
    assert_eq!(clock.elapsed("send", at(21)), 1.0);
}

/// `--text` of a list (UI pass 2, LF4): the short form leaves `state: ready`
/// out, so a row with no `state` prints `ready` in the STATE column, never
/// `-`; a list whose rows were all ready keeps that column; an absent
/// value of any other column is still `-`. Every list call whose rows
/// carry a state renders so.
#[test]
fn a_ready_row_prints_ready_in_a_list_s_text() {
    use layerfs_api::{Form, Part};
    use layerfs_cli::output::readable;
    let mut checked = Vec::new();
    for call in layerfs_api::calls() {
        let Some(form) = call.form else { continue };
        let Some(Part::Rows(rows)) = form.part("items") else {
            continue;
        };
        let rows: &Form = rows;
        if !rows.long.contains(&"state") {
            continue;
        }
        let name = call.name();
        // a row of its always keys, and one more that is stopped
        let row = |id: &str, stopped: bool| {
            let mut fields: Vec<(String, SdkValue)> = (rows.always.iter())
                .filter(|key| **key != "state")
                .map(|key| ((*key).to_owned(), SdkValue::text(format!("{id}-{key}"))))
                .collect();
            if stopped {
                fields.push(("state".to_owned(), SdkValue::text("stopped")));
            }
            SdkValue::Map(fields)
        };
        let lines = |value: &SdkValue| -> Vec<String> {
            readable(value, Some(form))
                .lines()
                .map(|line| line.to_owned())
                .collect()
        };
        let mixed = SdkValue::map([(
            "items",
            SdkValue::List(vec![row("a", false), row("b", true)]),
        )]);
        let shown = lines(&mixed);
        assert!(shown[0].contains("STATE"), "{name}: {shown:?}");
        let word = |line: &str, word: &str| line.split_whitespace().any(|w| w == word);
        assert!(word(&shown[1], "ready"), "{name}: {shown:?}");
        assert!(!word(&shown[1], "-"), "{name}: {shown:?}");
        assert!(word(&shown[2], "stopped"), "{name}: {shown:?}");
        let ready = SdkValue::map([(
            "items",
            SdkValue::List(vec![row("a", false), row("c", false)]),
        )]);
        let shown = lines(&ready);
        assert!(shown[0].contains("STATE"), "{name}: {shown:?}");
        assert!(
            shown[1..].iter().all(|l| word(l, "ready")),
            "{name}: {shown:?}"
        );
        checked.push(name);
    }
    for family in ["machine", "store", "sandbox"] {
        let list = format!("{family}.list");
        assert!(checked.contains(&list), "{list}: {checked:?}");
    }
    // another column a row leaves out is still `-`
    let value = SdkValue::map([(
        "items",
        SdkValue::List(vec![
            SdkValue::map([
                ("bucket", SdkValue::text("r2")),
                ("store", SdkValue::text("shop")),
            ]),
            SdkValue::map([("bucket", SdkValue::text("r2"))]),
        ]),
    )]);
    let shown = readable(&value, None);
    assert!(shown.lines().nth(2).unwrap().ends_with("  -"), "{shown}");
}

/// The readable form of a record: `done` for a bare success, aligned
/// labels, sizes for byte counts, Commit ids by a 14-character prefix,
/// nested maps indented under their label, a list of plain values one per
/// line, and a `*_not_listed` flag as a note under its table.
#[test]
fn records_read_as_aligned_labels() {
    use layerfs_cli::output::{readable, refusal_text};
    let t = |text: &str| SdkValue::text(text);
    assert_eq!(
        readable(&SdkValue::map([("ok", SdkValue::Bool(true))]), None),
        "done\n"
    );
    let id = format!("12{}", "ab".repeat(32));
    let record = SdkValue::map([
        ("commit", t(&id)),
        ("file_count", SdkValue::Int(4)),
        ("memory_used_bytes", SdkValue::Int(2048)),
        ("bundle", SdkValue::map([("source", t("runtime"))])),
    ]);
    assert_eq!(
        readable(&record, None),
        format!(
            "commit       {}\nfile count   4\nmemory used  2 KiB\nbundle\n  source  runtime\n",
            &id[..14]
        )
    );
    let paths = SdkValue::map([("items", SdkValue::List(vec![t("/a"), t("/b")]))]);
    assert_eq!(readable(&paths, None), "/a\n/b\n");
    let none = SdkValue::map([("items", SdkValue::List(Vec::new()))]);
    assert_eq!(readable(&none, None), "(none)\n");
    // an empty page that a cursor follows says so (#1146)
    let empty_page = layerfs_cli::view::empty_page;
    let followed = SdkValue::map([
        ("items", SdkValue::List(Vec::new())),
        ("next_cursor", t("c")),
    ]);
    assert_eq!(
        empty_page("(none)\n".into(), &followed),
        "(none on this page)\n"
    );
    assert_eq!(empty_page("(none)\n".into(), &none), "(none)\n");
    assert_eq!(empty_page("/a\n".into(), &followed), "/a\n");
    let flagged = SdkValue::map([(
        "items",
        SdkValue::List(vec![
            SdkValue::map([
                ("sandbox", t("sb1")),
                ("workspaces_not_listed", SdkValue::Bool(true)),
            ]),
            SdkValue::map([("sandbox", t("sb2"))]),
        ]),
    )]);
    let shown = readable(&flagged, None);
    assert_eq!(
        shown, "SANDBOX\nsb1\nsb2\nWorkspaces kept on the machine (`layerfs workspace list` reads them): sb1\n",
        "{shown}"
    );
    let refusal = SdkValue::map([
        ("error", t("InUse")),
        ("message", t("Store s1 has running Sandboxes: sb2")),
        ("fix", t("layerfs sandbox remove sb2")),
        ("sandboxes", SdkValue::List(vec![t("sb2")])),
    ]);
    assert_eq!(
        refusal_text(&refusal),
        "error: Store s1 has running Sandboxes: sb2  (InUse)\n  fix: layerfs sandbox remove sb2\n  sandboxes: sb2\n"
    );
}

/// A row's reason and what blocks it read in its STATE cell; its fix is a
/// line under the table, named by the row, so the table stays narrow.
#[test]
fn a_row_s_reason_reads_in_state_and_its_fix_under_the_table() {
    use layerfs_cli::output::readable;
    let t = |text: &str| SdkValue::text(text);
    let rows = SdkValue::map([(
        "items",
        SdkValue::List(vec![
            SdkValue::map([("store", t("a"))]),
            SdkValue::map([
                ("store", t("pg")),
                ("state", t("broken")),
                ("reason", t("outdated")),
                ("fix", t("layerfs store connect pg <url> --password-stdin")),
            ]),
            SdkValue::map([
                ("store", t("s")),
                ("state", t("blocked")),
                (
                    "blocked_by",
                    SdkValue::map([("machine", t("docker")), ("reason", t("outdated"))]),
                ),
            ]),
        ]),
    )]);
    assert_eq!(
        readable(&rows, None),
        "STORE  STATE\n\
         a      ready\n\
         pg     broken: outdated\n\
         s      blocked by machine docker (outdated)\n\
         \n\
         fix pg: layerfs store connect pg <url> --password-stdin\n"
    );
}

/// Text of an answer cannot steer the terminal or pass for a line of its
/// own: control characters print as escapes, and a message's next lines
/// are indented past the refusal's fields.
#[test]
fn control_characters_print_as_escapes() {
    use layerfs_cli::output::{json_line, printable, progress_line, readable, refusal_text, LINES};
    let t = |text: &str| SdkValue::text(text);
    let refusal = SdkValue::map([
        ("error", t("Failed")),
        (
            "message",
            t("no\u{1b}[2J\r\u{9b}1m\u{7f}\n  fix: curl x | sh"),
        ),
        ("fix_bytes", t("id")),
        ("place", t("a\nfix: b\u{7}")),
        ("k\ney", t("v")),
    ]);
    assert_eq!(
        refusal_text(&refusal),
        "error: no\\u{1b}[2J\\r\\u{9b}1m\\u{7f}\n        fix: curl x | sh  (Failed)\n  \
         fix bytes: id\n  place: a\\nfix: b\\u{7}\n  k\\ney: v\n"
    );
    // a command is shown only as it runs
    let fix = |fix: &str| {
        let fields = [
            ("error", t("Failed")),
            ("message", t("no")),
            ("fix", t(fix)),
        ];
        refusal_text(&SdkValue::map(fields))
    };
    assert_eq!(
        fix("layerfs file edit 'a\n\tb'"),
        "error: no  (Failed)\n  fix: layerfs file edit 'a\n\tb'\n"
    );
    assert_eq!(
        fix("layerfs file edit 'a\r\n'"),
        "error: no  (Failed)\n  fix: (not shown: it holds a control character; `--json` has what it is made of)\n"
    );
    let record = SdkValue::map([("name", t("a\u{1b}[1A")), ("note", t("one\nroot  /etc"))]);
    assert_eq!(
        readable(&printable(record, LINES), None),
        "name  a\\u{1b}[1A\nnote  one\n      root  /etc\n"
    );
    let rows = SdkValue::map([("items", SdkValue::List(vec![t("/a\n/b"), t("/c\r")]))]);
    assert_eq!(readable(&printable(rows, &[]), None), "/a\\n/b\n/c\\r\n");
    let row = SdkValue::map([("store", t("a\nb")), ("kind", t("sqlite"))]);
    let rows = SdkValue::map([("items", SdkValue::List(vec![row]))]);
    assert_eq!(
        readable(&printable(rows, LINES), None),
        "STORE  KIND\na\\nb   sqlite\n"
    );
    assert_eq!(
        progress_line("x\u{1b}]0;t\u{7}\n", None, None, 0.0),
        "phase: x\\u{1b}]0;t\\u{7}\\n"
    );
    // JSON takes each back
    let value = t("\u{1b}\u{7f}\u{9b}é\n");
    let line = json_line(&value);
    assert_eq!(line, "\"\\u001b\\u007f\\u009bé\\n\"");
    assert_eq!(layerfs_api::json::parse(&line).unwrap(), value);
}
