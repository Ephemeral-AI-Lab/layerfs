use crate::support::{
    disabled_scope,
    filesystem::CountingProvider,
    topology::{update_resident, Rowset, Shape, ROOT},
};
use layerfs_content::compare::text::MAXIMUM_TEXT_BYTES;
use layerfs_content::compare::Memo;
use layerfs_content::file::read_all_bounded;
use layerfs_content::filesystem::name::path::PathName;
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::{FilesystemResources, FilesystemRootId};
use layerfs_content::merge::{paths_with_markers, text_has_markers};
use layerfs_content::{construct_bytes, ConstructionPolicy, ContentError, ObjectRole};

const BLOCK: &[u8] = b"<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs";

fn save_files(files: &[(&str, &[u8])]) -> (crate::support::topology::Tree, FilesystemRootId) {
    let mut shape = Shape::new();
    let serials: Vec<_> = files
        .iter()
        .map(|(name, _)| shape.file(ROOT, name))
        .collect();
    let mut tree = shape.build();
    let mut rows = Rowset::new();
    let policy = ConstructionPolicy::frozen_default();
    for ((_, bytes), serial) in files.iter().zip(serials) {
        let mut inode = tree.stored(serial);
        let file = disabled_scope(|scope| {
            construct_bytes(
                policy,
                &policy.capacities(),
                bytes,
                &mut tree.store,
                scope.child("file"),
            )
        })
        .unwrap();
        inode.content_root = file.root;
        rows = rows.value(serial, inode);
    }
    let (saved, emitted) = update_resident(&tree, &rows, FilesystemResources::default());
    tree.store.absorb(&emitted);
    (tree, saved.unwrap().root)
}

/// Files whose marker block, separator or text test meets a window's end,
/// by name.
fn window_cases() -> Vec<(&'static str, Vec<u8>)> {
    let window = MAXIMUM_TEXT_BYTES as usize;
    let mut split_open = vec![b'x'; window - 5];
    split_open.push(b'\n');
    split_open.extend_from_slice(BLOCK);

    let mut split_utf8 = vec![b'x'; window - 2];
    split_utf8.extend_from_slice("🦀\n".as_bytes());
    split_utf8.extend_from_slice(BLOCK);

    let mut split_separator = b"<<<<<<< ours\n".to_vec();
    split_separator.resize(2 * window - 4, b'x');
    split_separator.extend_from_slice(b"\n=======\n>>>>>>> theirs\n");
    let mut bad_separator = split_separator.clone();
    bad_separator.insert(2 * window + 4, b' ');

    let mut late_nul = BLOCK.to_vec();
    late_nul.push(b'\n');
    late_nul.resize(window + 1, b'x');
    let mut incomplete_utf8 = late_nul.clone();
    incomplete_utf8.extend_from_slice(&[0xf0, 0x9f]);
    let mut invalid_utf8 = late_nul.clone();
    invalid_utf8.extend_from_slice(&[0xe0, 0x80, 0x80]);
    late_nul.push(0);

    vec![
        ("small", BLOCK.to_vec()),
        ("split-open", split_open),
        ("split-utf8", split_utf8),
        ("split-separator", split_separator),
        ("bad-separator", bad_separator),
        ("late-nul", late_nul),
        ("incomplete-utf8", incomplete_utf8),
        ("invalid-utf8", invalid_utf8),
    ]
}

fn saved(cases: &[(&'static str, Vec<u8>)]) -> (crate::support::topology::Tree, FilesystemRootId) {
    let files: Vec<(&str, &[u8])> = (cases.iter())
        .map(|(name, bytes)| (*name, bytes.as_slice()))
        .collect();
    save_files(&files)
}

#[test]
fn conflict_markers_are_found_across_windows_and_keep_text_semantics() {
    let mut cases = window_cases();
    cases.push(("unlisted", BLOCK.to_vec()));
    let (tree, root) = saved(&cases);
    let paths = [
        "/late-nul",
        "/split-separator",
        "/small",
        "/bad-separator",
        "/split-utf8",
        "/missing",
        "/split-open",
        "/incomplete-utf8",
        "/invalid-utf8",
    ]
    .map(str::to_owned);
    let found =
        disabled_scope(|scope| paths_with_markers(&tree.store, root, &paths, &[], scope)).unwrap();
    let marked: Vec<_> = found.iter().filter(|f| f.2).map(|f| f.0.as_str()).collect();
    assert_eq!(
        marked,
        ["/split-separator", "/small", "/split-utf8", "/split-open"]
    );
    assert_eq!(found.len(), paths.len() - 1, "every file but /missing");
}

/// One predicate (#272 P3): a merge seeds a conflicted file's verdict from
/// its whole bytes, and a later check scans a file past one window in
/// windows. They agree on every window case; on a marked block that ends at
/// or straddles the first window's end in a file longer than one window,
/// with and without a final newline; and on CRLF lines (#276). A block
/// re-saved with CRLF or mixed line endings is marked, also with its
/// separator across the first window's end or with the separator line's
/// `\r` as that window's last byte. A lone CRLF separator is not, nor is a
/// separator line with a second `\r` or text after its `\r` (also past the
/// scan's line prefix), nor an opening line without its space. Most cases
/// also come past one window, where the windowed scan decides them.
#[test]
fn the_windowed_scan_agrees_with_the_whole_file_predicate() {
    let window = MAXIMUM_TEXT_BYTES as usize;
    let crlf: &[u8] = b"<<<<<<< ours\r\nleft\r\n=======\r\nright\r\n>>>>>>> theirs\r\n";
    let mut crlf_split = vec![b'x'; window - 30];
    crlf_split.extend_from_slice(b"\r\n");
    crlf_split.extend_from_slice(crlf);
    // The separator line's `\r` is the first window's last byte, and `after`
    // starts the second window.
    let cr_at_window_end = |after: &[u8]| {
        let mut bytes = b"<<<<<<< ours\r\n".to_vec();
        bytes.resize(window - 10, b'x');
        bytes.extend_from_slice(b"\r\n=======\r");
        assert_eq!(bytes.len(), window);
        bytes.extend_from_slice(after);
        bytes.extend_from_slice(b"right\r\n>>>>>>> theirs\r\n");
        bytes
    };
    // Past one window, so the windowed scan decides it.
    let padded = |bytes: &[u8]| {
        let mut padded = vec![b'x'; window];
        padded.extend_from_slice(b"\r\n");
        padded.extend_from_slice(bytes);
        padded
    };
    let mixed: &[u8] = b"<<<<<<< ours\nleft\r\n=======\r\nright\n>>>>>>> theirs\r\n";
    let alone: &[u8] = b"text\r\n=======\r\nmore\r\n";
    let two_cr: &[u8] = b"<<<<<<< ours\r\n=======\r\r\n>>>>>>> theirs\r\n";
    let cr_text: &[u8] = b"<<<<<<< ours\r\n=======\rx\r\n>>>>>>> theirs\r\n";
    // Longer than the scan's line prefix, which holds just `=======\r` and
    // the next byte.
    let long_two_cr: &[u8] = b"<<<<<<< ours\r\n=======\r\rxxxxxxxx\r\n>>>>>>> theirs\r\n";
    let long_cr_text: &[u8] = b"<<<<<<< ours\r\n=======\rxxxxxxxx\r\n>>>>>>> theirs\r\n";
    let no_space: &[u8] = b"<<<<<<<\r\n=======\r\n>>>>>>> theirs\r\n";
    let crlf_cases: Vec<(&str, Vec<u8>, bool)> = vec![
        ("crlf", crlf.to_vec(), true),
        ("crlf-padded", padded(crlf), true),
        ("crlf-split", crlf_split, true),
        ("crlf-mixed", mixed.to_vec(), true),
        ("crlf-mixed-padded", padded(mixed), true),
        ("crlf-cr-at-window-end", cr_at_window_end(b"\n"), true),
        ("crlf-separator-alone", alone.to_vec(), false),
        ("crlf-separator-alone-padded", padded(alone), false),
        ("crlf-separator-two-cr", two_cr.to_vec(), false),
        ("crlf-separator-two-cr-padded", padded(two_cr), false),
        ("crlf-separator-text", cr_text.to_vec(), false),
        ("crlf-separator-text-padded", padded(cr_text), false),
        ("crlf-long-two-cr-padded", padded(long_two_cr), false),
        ("crlf-long-text-padded", padded(long_cr_text), false),
        ("crlf-open-without-space-padded", padded(no_space), false),
        (
            "crlf-two-cr-at-window-end",
            cr_at_window_end(b"\r\n"),
            false,
        ),
        ("crlf-text-at-window-end", cr_at_window_end(b"x\n"), false),
    ];
    let mut cases = window_cases();
    let added = cases.len();
    let mut verdicts = Vec::new();
    for (name, bytes, marked) in crlf_cases {
        cases.push((name, bytes));
        verdicts.push(marked);
    }
    // The block starts this many bytes before the first window's end.
    let edges = [
        ("block-ends-at-window", BLOCK.len(), "\nafter"),
        ("block-ends-at-window-lf", BLOCK.len(), "\nafter\n"),
        ("block-straddles-window", 20, ""),
        ("block-straddles-window-lf", 20, "\n"),
    ];
    for (name, before, tail) in edges {
        let mut bytes = vec![b'x'; window - before - 1];
        bytes.push(b'\n');
        bytes.extend_from_slice(BLOCK);
        bytes.extend_from_slice(tail.as_bytes());
        assert!(bytes.len() > window, "{name}");
        cases.push((name, bytes));
        verdicts.push(true);
    }
    assert_eq!(cases.len() - added, verdicts.len());
    for ((name, bytes), marked) in cases[added..].iter().zip(&verdicts) {
        assert_eq!(text_has_markers(bytes), *marked, "{name}");
    }
    let (tree, root) = saved(&cases);
    let paths: Vec<String> = cases.iter().map(|(name, _)| format!("/{name}")).collect();
    let found =
        disabled_scope(|scope| paths_with_markers(&tree.store, root, &paths, &[], scope)).unwrap();
    assert_eq!(found.len(), cases.len());
    for ((name, bytes), (path, _, marked)) in cases.iter().zip(&found) {
        assert_eq!(path, &format!("/{name}"));
        assert_eq!(*marked, text_has_markers(bytes), "{name}");
    }
    let marked = found.iter().filter(|f| f.2).count();
    assert!(
        marked > 0 && marked < found.len(),
        "both verdicts: {found:?}"
    );
}

#[test]
fn small_conflict_markers_keep_the_whole_file_read_path() {
    let (tree, root) = save_files(&[("small", BLOCK)]);
    let store = CountingProvider::new(&tree.store);
    let found = disabled_scope(|scope| {
        paths_with_markers(&store, root, &["/small".to_owned()], &[], scope)
    })
    .unwrap();
    assert!(matches!(found.as_slice(), [(path, _, true)] if path == "/small"));
    // The same Store work as the path lookup, its pages shared through one
    // memo (#272), plus one bounded whole-file read.
    let reference = CountingProvider::new(&tree.store);
    let pages = Memo::new(&reference);
    let table = TreeTable::open(&pages, root).unwrap();
    let name = PathName::new("small").unwrap();
    let serial = table
        .lookup(&pages, table.root_serial(), &name)
        .unwrap()
        .unwrap();
    let value = table.value(&pages, serial).unwrap().unwrap();
    let mut bytes = Vec::new();
    disabled_scope(|scope| {
        read_all_bounded(
            &reference,
            value.content_root,
            MAXIMUM_TEXT_BYTES,
            &mut bytes,
            scope.child("read"),
        )
    })
    .unwrap();
    assert_eq!(bytes, BLOCK);
    assert_eq!(found[0].1, value.content_root);
    assert_eq!(store.waves(), reference.waves());
    assert_eq!(store.demanded(), reference.demanded());
}

#[test]
fn a_known_root_is_decided_by_its_verdict_and_never_read() {
    let mut big = BLOCK.to_vec();
    big.push(b'\n');
    big.resize(MAXIMUM_TEXT_BYTES as usize + 10, b'x');
    let files: [(&str, &[u8]); 3] = [("marked", BLOCK), ("plain", b"no block\n"), ("big", &big)];
    let (mut tree, root) = save_files(&files);
    let paths = ["/marked", "/plain", "/big"].map(str::to_owned);
    let first =
        disabled_scope(|scope| paths_with_markers(&tree.store, root, &paths, &[], scope)).unwrap();
    let marked: Vec<_> = first.iter().map(|f| f.2).collect();
    assert_eq!(marked, [true, false, true]);
    // Every content root damaged and every verdict inverted: the answers are
    // the verdicts given, so no content root was read to check one.
    let mut known: Vec<_> = first.iter().map(|&(_, id, marked)| (id, !marked)).collect();
    known.sort_unstable();
    for &(_, id, _) in &first {
        tree.store.overwrite(id, Vec::new());
    }
    let again =
        disabled_scope(|scope| paths_with_markers(&tree.store, root, &paths, &known, scope))
            .unwrap();
    let marked: Vec<_> = again.iter().map(|f| f.2).collect();
    assert_eq!(marked, [false, true, false]);
    // A root without a verdict is still read, among known ones (a changed
    // root) or with none: here it refuses.
    let big = first[2].1;
    known.retain(|&(id, _)| id != big);
    for known in [&known[..], &[]] {
        let unknown =
            disabled_scope(|scope| paths_with_markers(&tree.store, root, &paths, known, scope));
        assert!(matches!(unknown, Err(ContentError::IdentityMismatch)));
    }
}

#[test]
fn scanning_an_oversized_binary_file_stops_at_its_first_binary_window() {
    let mut bytes = BLOCK.to_vec();
    bytes.extend_from_slice(b"\n\0");
    bytes.resize(3 * MAXIMUM_TEXT_BYTES as usize, b'x');
    bytes.extend_from_slice(b"unique damaged tail");
    let (mut tree, root) = save_files(&[("binary", &bytes)]);
    let &(late_chunk, _) = tree
        .store
        .order()
        .iter()
        .rev()
        .find(|(_, role)| *role == ObjectRole::Chunk)
        .unwrap();
    tree.store.overwrite(late_chunk, Vec::new());
    // The damaged tail is never read: the NUL in the first window decides.
    let found = disabled_scope(|scope| {
        paths_with_markers(&tree.store, root, &["/binary".to_owned()], &[], scope)
    })
    .unwrap();
    assert!(matches!(found.as_slice(), [(_, _, false)]), "{found:?}");
}

#[test]
fn scanning_an_oversized_file_propagates_a_late_provider_failure() {
    let mut bytes = BLOCK.to_vec();
    bytes.push(b'\n');
    bytes.resize(MAXIMUM_TEXT_BYTES as usize + 10, b'x');
    bytes.extend_from_slice(b"unique damaged tail");
    let (mut tree, root) = save_files(&[("damaged", &bytes)]);
    let &(late_chunk, _) = tree
        .store
        .order()
        .iter()
        .rev()
        .find(|(_, role)| *role == ObjectRole::Chunk)
        .unwrap();
    tree.store.overwrite(late_chunk, Vec::new());
    let found = disabled_scope(|scope| {
        paths_with_markers(&tree.store, root, &["/damaged".to_owned()], &[], scope)
    });
    assert!(matches!(found, Err(ContentError::IdentityMismatch)));
}

/// Unique lines of lowercase text: no NUL, no marker, every chunk distinct.
fn plain_text(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    (0..len)
        .map(|at| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if at % 61 == 60 {
                b'\n'
            } else {
                b'a' + (state >> 27) as u8 % 26
            }
        })
        .collect()
}

/// Canonical bytes of the chunks `provider` was asked for.
fn chunk_bytes_read(tree: &crate::support::topology::Tree, provider: &CountingProvider) -> usize {
    let chunks: std::collections::BTreeSet<_> = tree
        .store
        .order()
        .iter()
        .filter(|(_, role)| *role == ObjectRole::Chunk)
        .map(|(id, _)| *id)
        .collect();
    provider
        .demanded()
        .intersection(&chunks)
        .map(|id| tree.store.canonical(*id).unwrap().len())
        .sum()
}

/// A scan reads payload through the window that holds the first binary byte
/// and none past it (#981, #272): the window just past a boundary when the NUL
/// is the window's first byte, the window before when it is the last byte. The
/// payload read is the window's bytes, rounded out to the chunks that straddle
/// its ends.
#[test]
fn a_binary_scan_reads_no_payload_past_the_window_with_its_first_nul() {
    let window = MAXIMUM_TEXT_BYTES as usize;
    let straddle = 2 * 32_789;
    for (nul, windows) in [(window, 2), (window - 1, 1)] {
        let mut bytes = plain_text(4 * window);
        bytes[nul] = 0;
        let (tree, root) = save_files(&[("binary", &bytes)]);
        let provider = CountingProvider::new(&tree.store);
        let found = disabled_scope(|scope| {
            paths_with_markers(&provider, root, &["/binary".to_owned()], &[], scope)
        })
        .unwrap();
        assert!(matches!(found.as_slice(), [(_, _, false)]), "{found:?}");
        let read = chunk_bytes_read(&tree, &provider);
        assert!(
            read >= windows * window && read <= windows * window + straddle,
            "a NUL at {nul} read {read} payload bytes, {windows} window(s) expected"
        );
    }
}

/// A scan reads its mapping pages ahead in full calls, not one call per window
/// (#272): the root page alone, then the leaves in calls of up to 32.
#[test]
fn a_scan_fetches_its_mapping_pages_in_full_calls_not_per_window() {
    let windows = 8;
    let bytes = plain_text(windows * MAXIMUM_TEXT_BYTES as usize);
    let (tree, root) = save_files(&[("text", &bytes)]);
    let pages = |wanted: ObjectRole| -> std::collections::BTreeSet<_> {
        let order = tree.store.order();
        order
            .iter()
            .filter(|(_, role)| *role == wanted)
            .map(|(id, _)| *id)
            .collect()
    };
    let (branches, leaves) = (
        pages(ObjectRole::ExtentBranch),
        pages(ObjectRole::ExtentLeaf),
    );
    assert!(
        branches.len() == 1 && leaves.len() > 1,
        "one branch over the leaves"
    );
    let provider = CountingProvider::new(&tree.store);
    let found = disabled_scope(|scope| {
        paths_with_markers(&provider, root, &["/text".to_owned()], &[], scope)
    })
    .unwrap();
    assert!(matches!(found.as_slice(), [(_, _, false)]), "{found:?}");
    let navigation: Vec<usize> = provider
        .calls()
        .iter()
        .filter(|call| {
            call.iter()
                .any(|id| branches.contains(id) || leaves.contains(id))
        })
        .map(Vec::len)
        .collect();
    let mut expected = vec![1];
    expected.extend(
        (0..leaves.len())
            .step_by(32)
            .map(|at| (leaves.len() - at).min(32)),
    );
    assert_eq!(navigation, expected, "{} leaves", leaves.len());
}
