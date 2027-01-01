//! layerfs-project#275: the counted SQL work of SDK `file.edit` on large
//! text files, on SQLite and on PostgreSQL. An edit reads the whole file to
//! prove the old text occurs once and that the file is UTF-8 without NUL;
//! when the new text's length differs it also reads and rewrites every byte
//! after the match. These pins hold how those reads grow with the file.
//!
//! Setup (not counted): the probe's tree, Branch `work`, then three text
//! files of 1, 4 and 16 MiB of numbered lines ending in one `needle` line,
//! each written by `file.write` (one Commit, chunked by content). Each case
//! is one `file.edit` on a **new Store open** (cold) with the SDK service's
//! object cache ([`SDK_CACHE_BYTES`], which lets the VFS read ahead), so its
//! counts include the call's connects and first prepares and the fused
//! Commit. Per file:
//!
//! - `start.same`: a line near the start, same length (no tail shift);
//! - `start.longer` / `start.shorter`: a line near the start, one byte
//!   longer / two bytes shorter (the whole tail shifts, from the back /
//!   from the front);
//! - `end.same` / `end.longer`: the last line, same length / longer (a
//!   short tail).
//!
//! Counts per role are `[connects, round_trips, statements, transactions]`
//! (support `round_trips.rs`): writer, control reader, Workspace readers.
//! Every case is printed (`RT_COUNTS`, with its time and the server's top
//! statements); round trips and statements are held within [`SPREAD`] of
//! the pin, the rest exactly.
//!
//! What the pins show (#275, measured 2026-12-04 on main with layerfs#1007):
//! a 16 MiB edit costs 64–74 PostgreSQL round trips in all (1 MiB 57–58,
//! 4 MiB 58–66), of which the Workspace reader's are 28–35 and the fused
//! Commit's writer 35–39. The search reads the file in sequential 128 KiB
//! windows through the VFS, whose read-ahead demands the chunks of 8 MiB
//! at once with the SDK's 16 MiB cache, and the tail shift then finds most
//! of them cached. Measured once more by hand, not pinned: a 64 MiB file
//! takes 79–91. With the harness's 64 KiB cache, too small to read ahead,
//! the same edits take 238–244 (16 MiB) and 740–754 (64 MiB): one demand per
//! window. A batched pass over the committed content (one mapping walk,
//! about 1 MiB object calls by byte budget) was measured at 73–83 for
//! 16 MiB with the SDK's cache, above these pins, and was not kept.
//!
//! #1492 (layerfs-project#413, #451) gives a whole-file stream of a file of
//! at most 64 MiB a three-quarter window (6 MiB) instead of the 8 MiB
//! window, so a 16 MiB edit's sequential read makes more Store demands.
//! The five 16 MiB cases move: the Workspace reader's statements on SQLite
//! 82/88/96/101/99 -> 92/99/107/112/110, and on PostgreSQL the Workspace
//! reader [1, 28, 26, 1]/[1, 32, 30, 1]/[1, 33, 31, 1]/[1, 33, 31, 1]/
//! [1, 35, 33, 1] -> [1, 38, 36, 1]/[1, 43, 41, 1]/[1, 44, 42, 1]/
//! [1, 44, 42, 1]/[1, 46, 44, 1]. The 1 MiB and 4 MiB cases and the control
//! reader are unchanged; the writer stays within the SPREAD.
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::SDK_CACHE_BYTES;
use rt::{branch_arg as branch, path_arg as path, t, Backend, Counts, Measured, Pin, Store};

/// SQLite: `[0, 0, statements, transactions]` per role, measured on main's
/// `edit.rs` with layerfs#1007's 128 KiB windows. #1409 (pages carried
/// through a Commit) took 1 to 9 of the writer's statements off each.
const SQLITE: &[Pin] = &[
    pin(
        "edit.01mib.start.same",
        [0, 0, 49, 6],
        [0, 0, 0, 0],
        [0, 0, 66, 4],
    ),
    pin(
        "edit.01mib.start.longer",
        [0, 0, 53, 6],
        [0, 0, 0, 0],
        [0, 0, 71, 4],
    ),
    pin(
        "edit.01mib.start.shorter",
        [0, 0, 58, 6],
        [0, 0, 0, 0],
        [0, 0, 77, 4],
    ),
    pin(
        "edit.01mib.end.same",
        [0, 0, 61, 6],
        [0, 0, 0, 0],
        [0, 0, 81, 4],
    ),
    pin(
        "edit.01mib.end.longer",
        [0, 0, 67, 6],
        [0, 0, 0, 0],
        [0, 0, 86, 4],
    ),
    pin(
        "edit.04mib.start.same",
        [0, 0, 64, 6],
        [0, 0, 0, 0],
        [0, 0, 84, 4],
    ),
    pin(
        "edit.04mib.start.longer",
        [0, 0, 45, 6],
        [0, 0, 0, 0],
        [0, 0, 67, 4],
    ),
    pin(
        "edit.04mib.start.shorter",
        [0, 0, 48, 6],
        [0, 0, 0, 0],
        [0, 0, 75, 4],
    ),
    pin(
        "edit.04mib.end.same",
        [0, 0, 51, 6],
        [0, 0, 0, 0],
        [0, 0, 79, 4],
    ),
    pin(
        "edit.04mib.end.longer",
        [0, 0, 56, 6],
        [0, 0, 0, 0],
        [0, 0, 85, 4],
    ),
    pin(
        "edit.16mib.start.same",
        [0, 0, 56, 6],
        [0, 0, 0, 0],
        [0, 0, 92, 4],
    ),
    pin(
        "edit.16mib.start.longer",
        [0, 0, 64, 6],
        [0, 0, 0, 0],
        [0, 0, 99, 4],
    ),
    pin(
        "edit.16mib.start.shorter",
        [0, 0, 67, 6],
        [0, 0, 0, 0],
        [0, 0, 107, 4],
    ),
    pin(
        "edit.16mib.end.same",
        [0, 0, 67, 6],
        [0, 0, 0, 0],
        [0, 0, 112, 4],
    ),
    pin(
        "edit.16mib.end.longer",
        [0, 0, 64, 6],
        [0, 0, 0, 0],
        [0, 0, 110, 4],
    ),
];

/// PostgreSQL: `[connects, round_trips, statements, transactions]` per role,
/// measured on the same code.
/// #412: a new session prepares what its call sends with its check:
/// `edit.01mib.start.same` 57 to 42, `edit.01mib.start.longer` 58 to 44,
/// `edit.01mib.start.shorter` 58 to 44, `edit.01mib.end.same` 58 to 44,
/// `edit.01mib.end.longer` 58 to 44 and 10 cases more.
/// #412: a Save's small transactions take one message each:
/// `edit.01mib.start.same` 42 to 40, `edit.01mib.start.longer` 44 to 42,
/// `edit.01mib.start.shorter` 44 to 42, `edit.01mib.end.same` 44 to 42,
/// `edit.01mib.end.longer` 44 to 42 and 10 cases more.
const POSTGRESQL: &[Pin] = &[
    pin(
        "edit.01mib.start.same",
        [1, 20, 39, 5],
        [0, 0, 0, 0],
        [1, 20, 20, 1],
    ),
    pin(
        "edit.01mib.start.longer",
        [1, 21, 40, 5],
        [0, 0, 0, 0],
        [1, 21, 21, 1],
    ),
    pin(
        "edit.01mib.start.shorter",
        [1, 21, 40, 5],
        [0, 0, 0, 0],
        [1, 21, 21, 1],
    ),
    pin(
        "edit.01mib.end.same",
        [1, 21, 40, 5],
        [0, 0, 0, 0],
        [1, 21, 21, 1],
    ),
    pin(
        "edit.01mib.end.longer",
        [1, 21, 40, 5],
        [0, 0, 0, 0],
        [1, 21, 21, 1],
    ),
    pin(
        "edit.04mib.start.same",
        [1, 19, 38, 5],
        [0, 0, 0, 0],
        [1, 23, 23, 1],
    ),
    pin(
        "edit.04mib.start.longer",
        [1, 20, 39, 5],
        [0, 0, 0, 0],
        [1, 27, 27, 1],
    ),
    pin(
        "edit.04mib.start.shorter",
        [1, 22, 41, 5],
        [0, 0, 0, 0],
        [1, 29, 29, 1],
    ),
    pin(
        "edit.04mib.end.same",
        [1, 22, 41, 5],
        [0, 0, 0, 0],
        [1, 29, 29, 1],
    ),
    pin(
        "edit.04mib.end.longer",
        [1, 22, 41, 5],
        [0, 0, 0, 0],
        [1, 30, 30, 1],
    ),
    pin(
        "edit.16mib.start.same",
        [1, 20, 39, 5],
        [0, 0, 0, 0],
        [1, 36, 36, 1],
    ),
    pin(
        "edit.16mib.start.longer",
        [1, 23, 42, 5],
        [0, 0, 0, 0],
        [1, 41, 41, 1],
    ),
    pin(
        "edit.16mib.start.shorter",
        [1, 23, 42, 5],
        [0, 0, 0, 0],
        [1, 42, 42, 1],
    ),
    pin(
        "edit.16mib.end.same",
        [1, 22, 41, 5],
        [0, 0, 0, 0],
        [1, 42, 42, 1],
    ),
    pin(
        "edit.16mib.end.longer",
        [1, 24, 43, 5],
        [0, 0, 0, 0],
        [1, 44, 44, 1],
    ),
];

/// The spread allowed on round trips and statements: the reads go through
/// the Store's shared object cache and the VFS read-ahead, as `large.rs`'s
/// big-file reads do (repeated runs here measured the same counts).
const SPREAD: u64 = 8;

const fn pin(case: &'static str, writer: Counts, control: Counts, workspace: Counts) -> Pin {
    Pin {
        case,
        writer,
        control,
        workspace,
    }
}

#[test]
fn sqlite_edit_large_counts() {
    let mut store = Store::sqlite("edit-large-sqlite");
    let measured = scenarios(&mut store);
    check(Backend::Sqlite, &measured, SQLITE);
}

#[test]
fn postgresql_edit_large_counts() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("edit_large") else {
        return;
    };
    let measured = scenarios(&mut store);
    check(Backend::Postgresql, &measured, POSTGRESQL);
}

/// Prints every case, then compares each with its pin: connects and
/// transactions exact, round trips and statements within [`SPREAD`].
fn check(backend: Backend, measured: &[Measured], pins: &[Pin]) {
    for m in measured {
        let server = m.server.as_ref().map_or("null".to_owned(), |s| s.json(8));
        println!(
            "RT_COUNTS {{\"pins\":\"edit_large\",\"backend\":\"{}\",\"case\":\"{}\",\"outcome\":\"{}\",\"writer\":{:?},\"control\":{:?},\"workspace\":{:?},\"round_trips\":{},\"statements\":{},\"ms\":{:.1},\"server\":{server}}}",
            backend.name(),
            m.case,
            m.outcome,
            m.roles[0],
            m.roles[1],
            m.roles[2],
            m.roles.iter().map(|r| r[1]).sum::<u64>(),
            m.roles.iter().map(|r| r[2]).sum::<u64>(),
            m.ms,
        );
    }
    let cases: Vec<&str> = measured.iter().map(|m| m.case.as_str()).collect();
    let pinned: Vec<&str> = pins.iter().map(|p| p.case).collect();
    assert_eq!(cases, pinned, "{} cases", backend.name());
    let mut wrong = Vec::new();
    for (m, pin) in measured.iter().zip(pins) {
        let expected = [pin.writer, pin.control, pin.workspace];
        let fits = m.roles.iter().zip(expected).all(|(got, want)| {
            got[0] == want[0]
                && got[3] == want[3]
                && got[1].abs_diff(want[1]) <= SPREAD
                && got[2].abs_diff(want[2]) <= SPREAD
        });
        if !fits {
            wrong.push(format!(
                "{}: measured {:?}, pinned {expected:?}",
                m.case, m.roles
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{}: off their pins:\n{}",
        backend.name(),
        wrong.join("\n")
    );
}

/// A text of about `mib` MiB of numbered lines, the last one `needle`.
fn big(mib: usize) -> Vec<u8> {
    let (mut text, mut n) = (Vec::with_capacity((mib << 20) + 64), 0u64);
    while text.len() < mib << 20 {
        text.extend_from_slice(format!("line {n} of a large text file\n").as_bytes());
        n += 1;
    }
    text.extend_from_slice(b"needle at the end\n");
    text
}

/// The cases on each file, in order: name, old text, new text. Each old
/// text occurs once in the file as the cases before it left it.
const CASES: [(&str, &str, &str); 5] = [
    ("start.same", "line 10 of a", "line 10 0f a"),
    ("start.longer", "line 20 of a", "line 20 of an"),
    ("start.shorter", "line 30 of a", "line 30 of"),
    ("end.same", "needle at the end", "needle at the END"),
    ("end.longer", "needle at the END", "needle at the very end"),
];

fn scenarios(store: &mut Store) -> Vec<Measured> {
    let source = store.dir.join("source");
    rt::build_tree(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("setup");
    rt::fork_work(&opened);
    let mut expected = Vec::new();
    for mib in [1, 4, 16] {
        let bytes = big(mib);
        opened
            .call(
                "file.write",
                vec![
                    branch(),
                    path(&format!("/big/b{mib:02}.txt")),
                    ("bytes", SdkValue::Bytes(bytes.clone())),
                ],
            )
            .unwrap();
        expected.push((mib, bytes));
    }
    opened.stop();
    let mut out = Vec::new();
    for (mib, mut bytes) in expected {
        let file = format!("/big/b{mib:02}.txt");
        for (name, old, new) in CASES {
            let case = format!("edit.{mib:02}mib.{name}");
            let opened = store.open_sized(&case, SDK_CACHE_BYTES);
            let fields = vec![
                branch(),
                path(&file),
                ("oldText", t(old)),
                ("newText", t(new)),
            ];
            let (measured, reply) = rt::measure_call(store, &opened, &case, "file.edit", fields);
            reply.unwrap_or_else(|e| panic!("{case}: {e}"));
            opened.stop();
            out.push(measured);
            let at = find_once(&bytes, old.as_bytes());
            bytes.splice(at..at + old.len(), new.bytes());
        }
        // The edits' result: writing the expected bytes changes nothing.
        let opened = store.open(&format!("check-{mib}"));
        let reply = opened
            .call(
                "file.write",
                vec![branch(), path(&file), ("bytes", SdkValue::Bytes(bytes))],
            )
            .unwrap();
        assert_eq!(
            reply.get_text("kind"),
            Some("UpToDate"),
            "{file} after the edits"
        );
        opened.stop();
    }
    out
}

/// The one position of `needle` in `haystack`.
fn find_once(haystack: &[u8], needle: &[u8]) -> usize {
    let mut found = haystack
        .windows(needle.len())
        .enumerate()
        .filter(|(_, w)| *w == needle)
        .map(|(i, _)| i);
    let at = found.next().expect("old text present");
    assert!(found.next().is_none(), "old text occurs once");
    at
}
