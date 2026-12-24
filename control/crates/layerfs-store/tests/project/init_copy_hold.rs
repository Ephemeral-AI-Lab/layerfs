//! A worker's folder copy for `project.init` is held by the Init that
//! reads it (spec v20): a `project.stage` `discard` (which `project delete`
//! sends to settle an Init whose owner is gone) leaves a held copy to that
//! Init, which removes it when it ends, and removes a copy nothing holds.
//! Until then the copy keeps what Init has to know of the source.
use layerfs_store::data::project::frame::{StageFrame, StageStep};
use layerfs_store::data::project::init::staged;
use layerfs_store::data::project::init::tree::{Reader, Record};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

fn root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-init-copy-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_discard_leaves_a_held_copy_and_removes_a_free_one() {
    let root = root("hold");
    let copy = "00112233aabbccdd";
    let folder = staged::folder(&root, copy);
    std::fs::create_dir_all(folder.join("src")).unwrap();
    std::fs::write(folder.join("src/main.rs"), b"fn main() {}\n").unwrap();
    let discard = StageFrame {
        store: "shop".to_owned(),
        name: "web".to_owned(),
        id: copy.to_owned(),
        step: StageStep::Discard,
    };

    // an Init reads it
    let held = staged::hold(&folder)
        .unwrap()
        .expect("nothing holds it yet");
    assert!(held.is_some());
    assert!(staged::hold(&folder).unwrap().is_none(), "held twice");
    let answer = staged::run(&root, &discard).unwrap();
    assert!(
        !answer.get_bool("discarded") && answer.get_bool("held"),
        "{answer:?}"
    );
    assert!(folder.join("src/main.rs").is_file());

    // its Init ended without removing it: the next discard does
    drop(held);
    let answer = staged::run(&root, &discard).unwrap();
    assert!(answer.get_bool("discarded"), "{answer:?}");
    assert!(!folder.exists());
    // gone already: nothing to discard, nothing held
    let answer = staged::run(&root, &discard).unwrap();
    assert!(!answer.get_bool("discarded") && !answer.get_bool("held"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_copy_keeps_the_evidence_of_its_source() {
    let root = root("evidence");
    let copy = "0123456789abcdef";
    let (evidence, mode) = (0xfedc_ba98_7654_3210, 0o640);
    let mut part = Vec::new();
    for (path, evidence) in [(b"known", Some(evidence)), (b"other", None)] {
        let (seconds, nanoseconds) = (1_700_000_000, 123_456_789);
        let bytes = b"text";
        let written = Record::Write {
            path,
            offset: 0,
            bytes,
        };
        let meta = Record::Meta {
            path,
            mode,
            seconds,
            nanoseconds,
            evidence,
        };
        written.encode(&mut part);
        let before = part.len();
        meta.encode(&mut part);
        assert_eq!(part.len() - before, meta.size());
    }
    let write = StageFrame {
        store: "shop".to_owned(),
        name: "web".to_owned(),
        id: copy.to_owned(),
        step: StageStep::Write(part),
    };
    let started = std::time::SystemTime::now();
    staged::run(&root, &write).unwrap();

    let folder = staged::folder(&root, copy);
    let file = |name: &str| std::fs::metadata(folder.join(name)).unwrap();
    for name in ["known", "other"] {
        let file = file(name);
        let modified = (file.mtime(), file.mtime_nsec());
        assert_eq!(
            (file.mode() & 0o7777, modified),
            (mode, (1_700_000_000, 123_456_789))
        );
    }
    let known = (file("known").atime(), file("known").atime_nsec());
    assert_eq!(known, layerfs_project::evidence_time(evidence));
    // Its own time of a file nothing is known of.
    let own = file("other").accessed().unwrap();
    assert!(own + std::time::Duration::from_secs(60) > started);
    let _ = std::fs::remove_dir_all(root);
}

/// The staging wire format under protocol 3: a file's metadata is `E` with
/// the source's evidence, a directory's or link's `M` without it; an older
/// caller's `M` for a file is the same bytes as an `M` here and is read as
/// metadata with no evidence (so the copy is digested; right, slower).
#[test]
fn a_files_evidence_travels_under_its_own_tag_and_an_older_m_is_read() {
    let meta = |evidence| Record::Meta {
        path: b"file",
        mode: 0o644,
        seconds: 1_700_000_000,
        nanoseconds: 5,
        evidence,
    };
    let evidence = 0xfedc_ba98_7654_3210;
    let mut file = Vec::new();
    meta(Some(evidence)).encode(&mut file);
    assert_eq!(file[0], b'E');
    let mut reader = Reader::new(&file);
    assert_eq!(reader.next_record().unwrap(), Some(meta(Some(evidence))));
    assert_eq!(reader.next_record().unwrap(), None);
    // What an older build sends for this file: an `M` with no evidence.
    let mut older = Vec::new();
    meta(None).encode(&mut older);
    assert_eq!(older[0], b'M');
    let mut reader = Reader::new(&older);
    assert_eq!(reader.next_record().unwrap(), Some(meta(None)));
    assert_eq!(reader.next_record().unwrap(), None);
}
