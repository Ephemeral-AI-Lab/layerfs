//! #818 R6: `file.grep` and `file.glob` on a large-file tree, pinned on both
//! backends: the probe's tree (10 folders of 100 files, a 2,000-line text)
//! plus `/big/` with a small file and four text files of 1, 4, 16 and
//! 64 MiB on Branch `work`, each chunked and ending in one `needle` line.
//! R6 widens grep's and glob's windows on PostgreSQL (byte bounds
//! unchanged); this shape shows the big files' reads are not moved by it
//! and, measured with `/usr/bin/time -l`, that the peak resident size does
//! not grow beyond the per-demand byte bound.
//!
//! `LAYERFS_RH_LARGE_SETUP_ONLY=1` builds and opens the Store without the
//! measured calls, for the peak of the setup alone (a memory receipt).
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use rt::{branch_arg as branch, path_arg as path, t, Backend, Counts, Measured, Pin, Store};

const NONE: Counts = [0, 0, 0, 0];

/// `[connects, round_trips, statements, transactions]` by role.
///
/// `grep.large` reads the big files' chunks through the reader's bounded
/// caches, and its round trips and statements vary a little from run to
/// run with the same code and the same Store (observed: SQLite warm 266 and
/// 267; with the big files written by Init instead, SQLite cold 289–293 and
/// warm 257–265, PostgreSQL warm 248–249); the cause is not diagnosed. They
/// are held within [`SPREAD`] of the pin; connects, transactions and every
/// other case are exact.
///
/// - #818 R6 (batch), measured once with R6 off and once on: PostgreSQL
///   `grep.large` cold 321 → 291, warm 280 → 255 (the 1k-file part's wider
///   folder pages and root windows; the big files' chunk demands are
///   unchanged); `glob.large` 21 / 5 unchanged (one five-entry folder).
///   SQLite unchanged (307 / 266–267, 40 / 22). Peak resident size of the
///   PostgreSQL test process 242.24 → 242.22 MB (setup alone 238.93 MB).
/// - #272 P1 (object batcher), measured once before and once after:
///   `grep.large` SQLite cold 307 → 226, warm 266 → 186 statements;
///   PostgreSQL cold 291 → 222, warm 255 → 185 round trips. The text
///   window asks the big files' chunk lengths once per lookahead and cuts
///   its fetches by exact bytes (256 KiB) instead of 32-object waves;
///   `glob.large` reads no big file and is unchanged.
/// - #997 (layerfs-project#274): the cold chain locate is the joined query
///   that carries the pack bodies (`locate_with_packs`): `glob.large` cold
///   −1 statement, round trips unchanged (the joined statement's prepare
///   takes the range read's trip); `grep.large` stays within [`SPREAD`].
/// - #412: a read finds the caches the last call left: statements
///   `glob.large.warm` 22 → 15.
const SQLITE: &[Pin] = &[
    // 64 KiB worst-case small cache (`rt::CACHE_BYTES`)
    pin("grep.large.cold", NONE, [0, 0, 226, 5], NONE),
    pin("grep.large.warm", NONE, [0, 0, 186, 5], NONE),
    pin("glob.large.cold", NONE, [0, 0, 40, 5], NONE),
    pin("glob.large.warm", NONE, [0, 0, 15, 5], NONE),
    // 16 MiB SDK cache (`layerfs_store_service::SDK_CACHE_BYTES`): matches
    // the 64 KiB cache because `file.grep` and `file.glob` read through
    // `Cached` / `ReadCache` / `KeptReads` (`LEFT_BYTES` = 1 MiB) and do not
    // use `store.cache` (`CanonicalCache`, sized by `cache_bytes`).
    pin("grep.large.sdk.cold", NONE, [0, 0, 226, 5], NONE),
    pin("grep.large.sdk.warm", NONE, [0, 0, 186, 5], NONE),
    pin("glob.large.sdk.cold", NONE, [0, 0, 40, 5], NONE),
    pin("glob.large.sdk.warm", NONE, [0, 0, 15, 5], NONE),
];

/// - #412: a read finds the caches the last call left: round trips
///   `glob.large.warm` 5 → 1.
/// - #412: a search reads the folders it comes to next together: round trips
///   `grep.large.cold` 222 → 193, `grep.large.warm` 185 → 170.
/// - #412: a search counts the names of the folders it reads together before
///   it lists them: round trips `grep.large.cold` 193 → 191.
const POSTGRESQL: &[Pin] = &[
    // 64 KiB worst-case small cache (`rt::CACHE_BYTES`)
    pin("grep.large.cold", NONE, [1, 191, 185, 0], NONE),
    pin("grep.large.warm", NONE, [0, 170, 170, 0], NONE),
    pin("glob.large.cold", NONE, [1, 21, 15, 0], NONE),
    pin("glob.large.warm", NONE, [0, 1, 1, 0], NONE),
    // 16 MiB SDK cache (`layerfs_store_service::SDK_CACHE_BYTES`): matches
    // the 64 KiB cache (see SQLITE note above).
    pin("grep.large.sdk.cold", NONE, [1, 191, 185, 0], NONE),
    pin("grep.large.sdk.warm", NONE, [0, 170, 170, 0], NONE),
    pin("glob.large.sdk.cold", NONE, [1, 21, 15, 0], NONE),
    pin("glob.large.sdk.warm", NONE, [0, 1, 1, 0], NONE),
];

/// The run-to-run spread allowed on `grep.large`'s round trips and
/// statements: the widest observed range (8, SQLite warm 257–265).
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
fn sqlite_large_counts() {
    let mut store = Store::sqlite("large-sqlite");
    if let Some(measured) = scenarios(&mut store) {
        check(Backend::Sqlite, &measured, SQLITE);
    }
}

#[test]
fn postgresql_large_counts() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("large") else {
        return;
    };
    if let Some(measured) = scenarios(&mut store) {
        check(Backend::Postgresql, &measured, POSTGRESQL);
    }
}

/// Compares each case with its pin: exact, except `grep.large`'s round
/// trips and statements, within [`SPREAD`].
fn check(backend: Backend, measured: &[Measured], pins: &[Pin]) {
    let cases: Vec<&str> = measured.iter().map(|m| m.case.as_str()).collect();
    let pinned: Vec<&str> = pins.iter().map(|p| p.case).collect();
    assert_eq!(cases, pinned, "{} cases", backend.name());
    let mut wrong = Vec::new();
    for (m, pin) in measured.iter().zip(pins) {
        let spread = if m.case.starts_with("grep.large") {
            SPREAD
        } else {
            0
        };
        let expected = [pin.writer, pin.control, pin.workspace];
        let fits = m.roles.iter().zip(expected).all(|(got, want)| {
            got[0] == want[0]
                && got[3] == want[3]
                && got[1].abs_diff(want[1]) <= spread
                && got[2].abs_diff(want[2]) <= spread
        });
        println!(
            "{} {}: measured {:?}, pinned {:?}",
            backend.name(),
            m.case,
            m.roles,
            expected
        );
        if !fits {
            wrong.push(m.case.clone());
        }
    }
    assert!(
        wrong.is_empty(),
        "{}: off their pins: {wrong:?}",
        backend.name()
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

fn scenarios(store: &mut Store) -> Option<Vec<Measured>> {
    let source = store.dir.join("source");
    rt::build_tree(&source);
    std::fs::create_dir_all(source.join("big")).unwrap();
    std::fs::write(source.join("big/small.txt"), "small\n").unwrap();
    store.init(&source, &mut |_, _| {});
    // The big files are written after Init, each one Commit with its one
    // construction producer, rather than packed by Init's parallel workers
    // in the order they finish.
    let opened = store.open("setup");
    rt::fork_work(&opened);
    for mib in [1, 4, 16, 64] {
        opened
            .call(
                "file.write",
                vec![
                    branch(),
                    path(&format!("/big/b{mib:02}.txt")),
                    ("bytes", SdkValue::Bytes(big(mib))),
                ],
            )
            .unwrap();
    }
    opened.stop();
    if std::env::var_os("LAYERFS_RH_LARGE_SETUP_ONLY").is_some() {
        return None;
    }
    let mut out = Vec::new();
    let mut case = |name: &str, method: &str, fields: Vec<(&'static str, SdkValue)>| {
        rt::cold_warm(
            store,
            &mut out,
            name,
            method,
            "ok",
            fields.clone(),
            Some(fields),
        );
    };
    case(
        "grep.large",
        "file.grep",
        vec![branch(), path("/"), ("pattern", t("needle"))],
    );
    case(
        "glob.large",
        "file.glob",
        vec![branch(), path("/big"), ("pattern", t("*"))],
    );
    let mut sdk_case = |name: &str, method: &str, fields: Vec<(&'static str, SdkValue)>| {
        rt::cold_warm_sized(
            store,
            &mut out,
            name,
            layerfs_store_service::SDK_CACHE_BYTES,
            method,
            "ok",
            fields.clone(),
            Some(fields),
        );
    };
    sdk_case(
        "grep.large.sdk",
        "file.grep",
        vec![branch(), path("/"), ("pattern", t("needle"))],
    );
    sdk_case(
        "glob.large.sdk",
        "file.glob",
        vec![branch(), path("/big"), ("pattern", t("*"))],
    );
    Some(out)
}
