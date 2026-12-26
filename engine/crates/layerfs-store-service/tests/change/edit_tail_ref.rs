//! layerfs-project#421: a `file.edit` that changes the length keeps the
//! unchanged tail by reference. Every shape reads back as the expected bytes,
//! chunks wholly after the edit keep their identities on padded data, and one
//! replacement copies less than two cells of unchanged bytes into the overlay
//! whatever the file's size.
use crate::installed;
use crate::support;

use layerfs_content::file::mapping::Extent;
use layerfs_content::file::FileView;
use layerfs_content::filesystem::{FilesystemRead, FilesystemRootId, LogicalPath};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::object::ObjectId;
use layerfs_content::ContentResult;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::Storage;
use layerfs_telemetry::timer::Timing;
use std::fs;
use support::Fixture;

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn edit(
    fixture: &Fixture,
    path: &str,
    old: &str,
    new: &str,
    all: bool,
) -> Result<SdkValue, String> {
    let mut fields = vec![
        ("branch", t("feat")),
        ("path", t(path)),
        ("oldText", t(old)),
        ("newText", t(new)),
    ];
    if all {
        fields.push(("replaceAll", SdkValue::Bool(true)));
    }
    fixture
        .try_call("file.edit", fields)
        .map_err(|refusal| refusal.code)
}

/// The file at `path` on Branch `feat` holds exactly `expected`.
fn holds(fixture: &Fixture, path: &str, expected: &str) {
    let reply = fixture.call(
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t(path)),
            ("content", t(expected)),
        ],
    );
    assert_eq!(reply.get_text("kind"), Some("UpToDate"), "{path}");
}

/// `len` bytes of numbered lines, with one unique `<mark-N>` at each of `marks`.
fn text(len: usize, marks: &[usize]) -> String {
    let (mut body, mut n) = (String::with_capacity(len + 64), 0u64);
    while body.len() < len {
        body.push_str(&format!("line {n} of the file, token{}\n", n % 7));
        n += 1;
    }
    body.truncate(len);
    for (index, at) in marks.iter().enumerate().rev() {
        body.insert_str(*at, &format!("<mark-{index}>"));
    }
    body
}

/// `len` bytes of numbered lines, with `mark` at `at`.
fn marked(len: usize, at: usize, mark: &str) -> String {
    let mut body = text(len, &[]);
    body.insert_str(at, mark);
    body
}

/// The extents of the committed file at `path` in the Commit `root` (hex).
fn extents(fixture: &Fixture, root: &str, path: &str) -> Vec<Extent> {
    let config = PersistenceConfig::sqlite(&fixture.host.config.path)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let handles =
        SqliteHandles::open_read_only(config, installed::BINDING, installed::CURSOR).unwrap();
    let storage = Storage::new(handles.storage).unwrap();
    let reader = storage.reader().unwrap();
    let root = FilesystemRootId(ObjectId::from_bytes(&unhex(root)).unwrap());
    let file = FilesystemRead::new(&reader, root)
        .unwrap()
        .resolve(&LogicalPath::new(path.trim_start_matches('/')).unwrap())
        .unwrap()
        .value;
    assert_eq!(file.kind, InodeKind::RegularFile);
    Timing::disabled(
        "edit-tail-ref.extents",
        |scope| -> ContentResult<Vec<Extent>> {
            let view = FileView::open(&reader, file.content_root, scope.child("view"))?;
            let mut cursor = view.extents().expect("a chunked file");
            let mut all = Vec::new();
            while let Some(extent) = cursor.next(&reader, scope)? {
                all.push(extent);
            }
            Ok(all)
        },
    )
    .0
    .unwrap()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

fn root_of(reply: &SdkValue) -> String {
    reply
        .get("commit")
        .and_then(|commit| commit.get_text("root"))
        .expect("a committed root")
        .to_owned()
}

fn full_chunks(fixture: &Fixture) -> u64 {
    fixture.service.store.save_counters().delta.chunk_depths[0]
}

#[test]
fn every_shape_reads_back_as_the_expected_bytes() {
    let original = text(1 << 20, &[0, 3_000, 1 << 19, (1 << 20) - 20, 1 << 20]);
    let small = text(40_000, &[100, 20_000]);
    let under = marked(131_072 - 9, 1_000, "<mark-0>");
    let over = marked(131_072 + 9, 1_000, "<cut-this-mark>");
    let fixture = Fixture::new("edit-tail-shapes", |source| {
        fs::write(source.join("a.txt"), &original).unwrap();
        fs::write(source.join("small.txt"), &small).unwrap();
        fs::write(source.join("under.txt"), &under).unwrap();
        fs::write(source.join("over.txt"), &over).unwrap();
        4
    });
    fixture.fork("feat");
    // An insert and a delete of one pair, every occurrence shorter and then
    // longer, at the very start and at the very end.
    let mut a = original.clone();
    for (old, new, all) in [
        ("<mark-1>", "<mark-one-is-longer>", false),
        ("<mark-3>", "<m3>", false),
        ("token3", "tok", true),
        ("token5", "TOKEN-five", true),
        ("<mark-0>", "begin <mark-0>", false),
        ("<mark-4>", "<mark-4> and more", false),
    ] {
        let replaced = a.matches(old).count() as i64;
        let reply = edit(&fixture, "/a.txt", old, new, all).expect(old);
        assert_eq!(reply.get_int("replaced"), Some(replaced), "{old}");
        a = if all {
            a.replace(old, new)
        } else {
            a.replacen(old, new, 1)
        };
        holds(&fixture, "/a.txt", &a);
    }
    // Two pairs in one call: the second moves the pieces the first left.
    let pair = |old: &str, new: &str, all: bool| {
        SdkValue::map([
            ("op", t("edit")),
            ("path", t("/a.txt")),
            ("oldText", t(old)),
            ("newText", t(new)),
            ("replaceAll", SdkValue::Bool(all)),
        ])
    };
    fixture.call(
        "file.edit",
        vec![
            ("branch", t("feat")),
            (
                "edits",
                SdkValue::List(vec![
                    pair("token1", "token-one-longer", true),
                    pair("token-one-longer\nline 9 ", "1\n9 ", false),
                ]),
            ),
        ],
    );
    a = a
        .replace("token1", "token-one-longer")
        .replacen("token-one-longer\nline 9 ", "1\n9 ", 1);
    holds(&fixture, "/a.txt", &a);

    let mut s = small.clone();
    for (old, new, all) in [
        ("<mark-0>", "<mark-zero-is-longer>", false),
        ("<mark-1>", "<m1>", false),
        ("token2", "t2", true),
    ] {
        assert!(edit(&fixture, "/small.txt", old, new, all).is_ok(), "{old}");
        s = if all {
            s.replace(old, new)
        } else {
            s.replacen(old, new, 1)
        };
        holds(&fixture, "/small.txt", &s);
    }
    // An insert that takes a whole-stored file past 128 KiB, and a delete
    // that takes a chunked one below it.
    edit(
        &fixture,
        "/under.txt",
        "<mark-0>",
        "<mark-zero-is-longer>",
        false,
    )
    .unwrap();
    holds(
        &fixture,
        "/under.txt",
        &under.replacen("<mark-0>", "<mark-zero-is-longer>", 1),
    );
    edit(&fixture, "/over.txt", "<cut-this-mark>", "", false).unwrap();
    holds(
        &fixture,
        "/over.txt",
        &over.replacen("<cut-this-mark>", "", 1),
    );
    fixture.cleanup();
}

#[test]
fn chunks_after_the_edit_keep_their_identities_on_padded_data() {
    // A 4 KiB block of text repeated to 4 MiB: a shifted tail cut again
    // lands elsewhere, so a re-chunked tail is new chunks.
    let mut block = String::new();
    while block.len() < 4096 {
        block.push_str("the quick brown fox jumps over the lazy dog 0123456789\n");
    }
    block.truncate(4096);
    let mut bytes: Vec<u8> = block.bytes().cycle().take(4 << 20).collect();
    let (at, old) = (40_000, "needle-9-bytes");
    bytes.splice(at..at, old.bytes());
    let fixture = Fixture::new("edit-tail-padded", |source| {
        fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    fixture.fork("feat");
    let base = fixture.call(
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t("/big.bin")),
            ("bytes", SdkValue::Bytes(bytes.clone())),
        ],
    );
    let before = extents(&fixture, &root_of(&base), "/big.bin");
    assert!(before.len() > 20, "the base is chunked");
    let full = full_chunks(&fixture);
    for (branch, new) in [("insert", "needle-9-bytes-X"), ("delete", "needle")] {
        fixture.call(
            "branch.fork",
            vec![("name", t(branch)), ("from", t("feat"))],
        );
        let reply = fixture
            .try_call(
                "file.edit",
                vec![
                    ("branch", t(branch)),
                    ("path", t("/big.bin")),
                    ("oldText", t(old)),
                    ("newText", t(new)),
                ],
            )
            .unwrap_or_else(|refusal| panic!("{branch}: {refusal:?}"));
        let after = extents(&fixture, &root_of(&reply), "/big.bin");
        let delta = new.len() as i64 - old.len() as i64;
        // Every base extent that starts at or after the edit is whole, and
        // whole again at its shifted offset in the new file.
        let tail: Vec<_> = before
            .iter()
            .filter(|e| e.offset >= at as u64 + 13)
            .collect();
        let kept: Vec<_> = after
            .iter()
            .filter(|e| e.offset >= at as u64 + new.len() as u64)
            .skip_while(|e| e.chunk_offset != 0)
            .collect();
        assert_eq!(tail.len(), kept.len(), "{branch}");
        for (was, now) in tail.iter().zip(&kept) {
            assert_eq!(
                (now.offset, now.chunk, now.chunk_offset, now.length),
                (
                    (was.offset as i64 + delta) as u64,
                    was.chunk,
                    was.chunk_offset,
                    was.length
                ),
                "{branch}"
            );
        }
        let fresh = after
            .iter()
            .filter(|e| !before.iter().any(|was| was.chunk == e.chunk))
            .count();
        assert!(fresh <= 2, "{branch}: {fresh} new chunks");
        assert!(
            full_chunks(&fixture) - full <= 2,
            "{branch}: chunks stored again"
        );
    }
    fixture.cleanup();
}

#[test]
fn one_replacement_copies_less_than_two_cells_whatever_the_file_size() {
    for (label, size) in [("tiny", 300), ("small", 40_000), ("large", 3 << 20)] {
        let body = text(size, &[size / 100, size / 2]);
        let fixture = Fixture::new(&format!("edit-tail-copy-{label}"), |source| {
            fs::write(source.join("a.txt"), &body).unwrap();
            1
        });
        fixture.fork("feat");
        let written = |fixture: &Fixture| {
            fixture
                .owner
                .client()
                .diagnostics()
                .unwrap()
                .payload_foreground
                .write_input_bytes
        };
        let before = written(&fixture);
        edit(
            &fixture,
            "/a.txt",
            "<mark-0>",
            "<mark-zero-is-longer>",
            false,
        )
        .unwrap();
        let copied = written(&fixture) - before - 20;
        assert!(
            copied < 2 * 4096,
            "{label}: {copied} unchanged bytes copied"
        );
        // A same-length edit writes its replacement and nothing else.
        let before = written(&fixture);
        edit(&fixture, "/a.txt", "<mark-1>", "<MARK-1>", false).unwrap();
        assert_eq!(written(&fixture) - before, 8, "{label}");
        fixture.cleanup();
    }
}
