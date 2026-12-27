//! Merge units on `branch.merge` (#352 F-057). Each test forks two Branches
//! from one seeded tree, changes each through the SDK (the later call
//! writes the later time), merges them with and without `units` and checks
//! the merged trees' decoded views and the result's `units`.
use crate::installed;
use crate::support;
use crate::view;

use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use support::{operation, write, Change, Fixture};

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn mv(from: &str, to: &str) -> SdkValue {
    SdkValue::map([("op", text("mv")), ("from", text(from)), ("to", text(to))])
}

fn rm(path: &str) -> SdkValue {
    operation("rm", path)
}

fn bare(patterns: &[&str]) -> SdkValue {
    SdkValue::List(patterns.iter().map(|p| text(p)).collect())
}

fn group(name: &str, patterns: &[&str]) -> SdkValue {
    SdkValue::map([("name", text(name)), ("patterns", bare(patterns))])
}

/// `/nm/{a,b,c}`, `/nm/lib/x`, `/out/hl` hard-linked to `/nm/hl`,
/// `/src/{s,t}`, `/top.txt`, `/p.tsbuildinfo`, `/lib/i.js`.
fn seeded(label: &str) -> Fixture {
    Fixture::new(label, |source| {
        for dir in ["nm/lib", "out", "src", "lib"] {
            fs::create_dir_all(source.join(dir)).unwrap();
        }
        for (path, bytes) in [
            ("nm/a", "a\n"),
            ("nm/b", "b\n"),
            ("nm/c", "c\n"),
            ("nm/lib/x", "x\n"),
            ("out/hl", "linked\n"),
            ("src/s", "1\n2\n3\n"),
            ("src/t", "t\n"),
            ("top.txt", "top\n"),
            ("p.tsbuildinfo", "p\n"),
            ("lib/i.js", "i\n"),
        ] {
            fs::write(source.join(path), bytes).unwrap();
        }
        fs::hard_link(source.join("out/hl"), source.join("nm/hl")).unwrap();
        16
    })
}

/// Forks `l` and `r` and applies `first` to its Branch, then `second` to
/// the other, so the second Branch's writes are the later ones.
fn sides(fixture: &Fixture, first: (&str, Vec<SdkValue>), second: (&str, Vec<SdkValue>)) {
    fixture.fork("l");
    fixture.fork("r");
    for (branch, changes) in [first, second] {
        if !changes.is_empty() {
            fixture.apply(branch, changes);
        }
    }
}

fn merge(fixture: &Fixture, name: &str, units: Option<SdkValue>) -> Result<SdkValue, SdkRefusal> {
    let mut fields = vec![
        ("branch", text("l")),
        ("with", text("r")),
        ("name", text(name)),
    ];
    if let Some(units) = units {
        fields.push(("units", units));
    }
    fixture.try_call("branch.merge", fields)
}

fn view(fixture: &Fixture, root: &str) -> Vec<String> {
    view::Viewer::open(
        &fixture.host.config.path,
        installed::BINDING,
        installed::CURSOR,
    )
    .view(root, false)
}

/// Equivalent unit decisions retain all decoded facts except the expected
/// merge-time stamp, which must equal each independent Commit's clock.
fn comparable_merge(fixture: &Fixture, reply: &SdkValue, stamped: &str) -> Vec<String> {
    let commit = fixture.call(
        "commit.get",
        vec![("commit", text(reply.get_text("commit").unwrap()))],
    );
    let clock = commit.get_int("createdMs").unwrap();
    let prefix = format!("{stamped} ");
    let viewer = view::Viewer::open(
        &fixture.host.config.path,
        installed::BINDING,
        installed::CURSOR,
    );
    let mut tree = viewer.view(reply.get_text("root").unwrap(), true);
    let row = tree
        .iter_mut()
        .find(|row| row.starts_with(&prefix))
        .unwrap();
    let start = row.find(" mtime=").unwrap() + " mtime=".len();
    let end = row[start..]
        .find(' ')
        .map_or(row.len(), |index| start + index);
    let (seconds, nanos) = row[start..end].split_once('.').unwrap();
    assert_eq!(
        seconds.parse::<i64>().unwrap() * 1000 + nanos.parse::<i64>().unwrap() / 1_000_000,
        clock
    );
    row.replace_range(start..end, "merge-time");
    tree
}

fn root_of(fixture: &Fixture, branch: &str) -> String {
    let commits = fixture.call("commit.list", vec![("branch", text(branch))]);
    support::items(&commits)[0]
        .get_text("root")
        .unwrap()
        .to_owned()
}

/// The view's lines under `prefix`, the prefix itself included.
fn under(view: &[String], prefix: &str) -> Vec<String> {
    view.iter()
        .filter(|line| {
            let path = line.split(' ').next().unwrap();
            path == prefix || path.starts_with(&format!("{prefix}/"))
        })
        .cloned()
        .collect()
}

fn outside(view: &[String], prefix: &str) -> Vec<String> {
    let inside = under(view, prefix);
    view.iter()
        .filter(|line| !inside.contains(line))
        .cloned()
        .collect()
}

fn units_of(reply: &SdkValue) -> &[SdkValue] {
    match reply.get("units") {
        Some(SdkValue::List(units)) => units,
        other => panic!("units: {other:?}"),
    }
}

fn int(value: &SdkValue, name: &str) -> i64 {
    match value.get(name) {
        Some(SdkValue::Int(n)) => *n,
        other => panic!("{name}: {other:?}"),
    }
}

fn read(fixture: &Fixture, branch: &str, path: &str) -> Option<String> {
    fixture
        .try_call(
            "file.read",
            vec![("branch", text(branch)), ("path", text(path))],
        )
        .ok()
        .map(|reply| reply.get_text("text").unwrap().to_owned())
}

#[test]
fn a_unit_one_side_changed_merges_as_today() {
    let fixture = seeded("f057-one-side");
    // Ours changes the unit, theirs only outside it: no unit is decided.
    sides(
        &fixture,
        ("l", vec![write("/nm/a", "a, ours\n"), rm("/nm/b")]),
        ("r", vec![write("/src/t", "t, theirs\n")]),
    );
    let plain = merge(&fixture, "plain", None).unwrap();
    let united = merge(&fixture, "united", Some(bare(&["nm"]))).unwrap();
    let expected = comparable_merge(&fixture, &plain, "/src/t");
    assert_eq!(expected, comparable_merge(&fixture, &united, "/src/t"));
    assert!(units_of(&united).is_empty());
    assert_eq!(
        read(&fixture, "united", "/nm/a").as_deref(),
        Some("a, ours\n")
    );
    assert_eq!(
        read(&fixture, "united", "/src/t").as_deref(),
        Some("t, theirs\n")
    );
    // Neither side changed `src`; theirs alone changed `nm/lib`'s unit.
    let other = merge(&fixture, "other", Some(bare(&["src/s", "lib"]))).unwrap();
    assert_eq!(expected, comparable_merge(&fixture, &other, "/src/t"));
    fixture.cleanup();
}

#[test]
fn a_unit_both_sides_changed_comes_whole_from_the_later_side() {
    let fixture = seeded("f057-whole");
    sides(
        &fixture,
        (
            "l",
            vec![
                write("/nm/a", "a, ours\n"),
                write("/nm/new", "ours only\n"),
                write("/src/s", "1, ours\n2\n3\n"),
            ],
        ),
        (
            "r",
            vec![
                write("/nm/a", "a, theirs\n"),
                rm("/nm/c"),
                write("/src/s", "1\n2\n3, theirs\n"),
            ],
        ),
    );
    // Without units `/nm/a` conflicts.
    let refused = merge(&fixture, "plain", None).expect_err("a text conflict");
    assert!(format!("{refused:?}").contains("Conflict"), "{refused:?}");
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    let units = units_of(&reply);
    assert_eq!(units.len(), 1, "{reply:?}");
    let decided = &units[0];
    assert_eq!(decided.get_text("unit"), Some("nm"));
    assert_eq!(decided.get_text("kept"), Some("theirs"));
    // Each side's two paths and `/nm` itself, whose time moved.
    assert_eq!(int(decided, "changedOurs"), 3);
    assert_eq!(int(decided, "changedTheirs"), 3);
    assert_eq!(int(decided, "dropped"), 3);
    assert!(decided.get_text("keptTime").unwrap().ends_with('Z'));
    assert_eq!(reply.get("unitsTruncated"), Some(&SdkValue::Bool(false)));
    // The unit is theirs exactly; outside it both sides' edits merged.
    let merged = view(&fixture, reply.get_text("root").unwrap());
    let theirs = view(&fixture, &root_of(&fixture, "r"));
    assert_eq!(under(&merged, "/nm"), under(&theirs, "/nm"));
    assert_eq!(
        read(&fixture, "m", "/src/s").as_deref(),
        Some("1, ours\n2\n3, theirs\n")
    );
    // The record keeps the units the merge ran with.
    let commits = fixture.call("commit.list", vec![("branch", text("m"))]);
    let head = support::items(&commits)[0].get_text("commit").unwrap();
    let record = fixture.call("commit.get", vec![("commit", text(head))]);
    let recorded = record.get("units").expect("units");
    assert_eq!(
        recorded,
        &SdkValue::List(vec![SdkValue::map([
            ("name", text("nm")),
            ("patterns", bare(&["nm"])),
        ])])
    );
    fixture.cleanup();
}

#[test]
fn ours_is_kept_on_a_tie() {
    let fixture = seeded("f057-tie");
    fixture.fork("l");
    fixture.fork("r");
    // Workspace writes carry the same time, 123 s, on both sides.
    fixture.workspace_commit("l", &[Change::Write("/nm/a", b"L\n")], 1, || {});
    fixture.workspace_commit("r", &[Change::Write("/nm/b", b"R\n")], 2, || {});
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    let units = units_of(&reply);
    assert_eq!(units[0].get_text("kept"), Some("ours"), "{reply:?}");
    assert!(units[0]
        .get_text("keptTime")
        .unwrap()
        .starts_with("1970-01-01T00:02:03"));
    assert_eq!(read(&fixture, "m", "/nm/a").as_deref(), Some("L\n"));
    assert_eq!(read(&fixture, "m", "/nm/b").as_deref(), Some("b\n"));
    fixture.cleanup();
}

#[test]
fn deleting_or_retyping_the_unit_root_is_a_change() {
    // Ours deletes the unit root last: it is absent in the result.
    let fixture = seeded("f057-delete");
    sides(
        &fixture,
        ("r", vec![write("/nm/a", "a, theirs\n")]),
        ("l", vec![rm("/nm")]),
    );
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    assert_eq!(
        units_of(&reply)[0].get_text("kept"),
        Some("ours"),
        "{reply:?}"
    );
    let merged = view(&fixture, reply.get_text("root").unwrap());
    assert!(under(&merged, "/nm").is_empty(), "{merged:?}");
    fixture.cleanup();
    // Theirs deletes it first and ours retypes it later: ours' file stands.
    let fixture = seeded("f057-retype");
    sides(
        &fixture,
        ("r", vec![rm("/nm")]),
        ("l", vec![rm("/nm"), write("/nm", "a file now\n")]),
    );
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    assert_eq!(
        units_of(&reply)[0].get_text("kept"),
        Some("ours"),
        "{reply:?}"
    );
    assert_eq!(read(&fixture, "m", "/nm").as_deref(), Some("a file now\n"));
    fixture.cleanup();
    // Theirs, later, keeps the directory it changed: ours' file is dropped.
    let fixture = seeded("f057-retype-lost");
    sides(
        &fixture,
        ("l", vec![rm("/nm"), write("/nm", "a file now\n")]),
        ("r", vec![write("/nm/a", "a, theirs\n")]),
    );
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    let merged = view(&fixture, reply.get_text("root").unwrap());
    let theirs = view(&fixture, &root_of(&fixture, "r"));
    assert_eq!(under(&merged, "/nm"), under(&theirs, "/nm"));
    fixture.cleanup();
}

#[test]
fn renames_across_and_within_a_unit() {
    let fixture = seeded("f057-renames");
    // Ours moves a file out of the unit, one into it and one within it;
    // theirs changes the unit later and wins it.
    sides(
        &fixture,
        (
            "l",
            vec![
                mv("/nm/a", "/moved_a"),
                mv("/top.txt", "/nm/top.txt"),
                mv("/nm/b", "/nm/b2"),
            ],
        ),
        ("r", vec![write("/nm/c", "c, theirs\n")]),
    );
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    let decided = &units_of(&reply)[0];
    assert_eq!(decided.get_text("kept"), Some("theirs"), "{reply:?}");
    // `a` and `b` gone, `top.txt` and `b2` added, and `/nm`'s time.
    assert_eq!(int(decided, "changedOurs"), 5);
    // `/nm/a` is back; the moved-out copy keeps its serial, a cross link.
    assert_eq!(int(decided, "crossLinks"), 1);
    let merged = view(&fixture, reply.get_text("root").unwrap());
    let theirs = view(&fixture, &root_of(&fixture, "r"));
    let mut expected = under(&theirs, "/nm");
    for line in &mut expected {
        if line.starts_with("/nm/a ") {
            line.push_str(" link=/moved_a");
        }
    }
    assert_eq!(under(&merged, "/nm"), expected);
    // Outside the unit: the move out stands, the move in is a deletion.
    assert_eq!(read(&fixture, "m", "/moved_a").as_deref(), Some("a\n"));
    assert_eq!(read(&fixture, "m", "/top.txt"), None);
    fixture.cleanup();
}

#[test]
fn a_directory_moved_out_of_a_lost_unit_is_restored_beside_its_move() {
    let fixture = seeded("f057-dir-move");
    sides(
        &fixture,
        ("l", vec![mv("/nm/lib", "/lib2")]),
        ("r", vec![write("/nm/a", "a, theirs\n")]),
    );
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(read(&fixture, "m", "/nm/lib/x").as_deref(), Some("x\n"));
    assert_eq!(read(&fixture, "m", "/lib2/x").as_deref(), Some("x\n"));
    let merged = view(&fixture, reply.get_text("root").unwrap());
    let theirs = view(&fixture, &root_of(&fixture, "r"));
    let strip = |lines: Vec<String>| -> Vec<String> {
        lines
            .iter()
            .map(|line| line.split(' ').take(2).collect::<Vec<_>>().join(" "))
            .collect()
    };
    assert_eq!(strip(under(&merged, "/nm")), strip(under(&theirs, "/nm")));
    fixture.cleanup();
}

#[test]
fn two_patterns_make_one_unit() {
    let build = group("build", &["lib", "*.tsbuildinfo"]);
    let fixture = seeded("f057-group");
    sides(
        &fixture,
        ("r", vec![write("/p.tsbuildinfo", "p, theirs\n")]),
        ("l", vec![write("/lib/i.js", "i, ours\n")]),
    );
    let reply = merge(&fixture, "m", Some(SdkValue::List(vec![build]))).unwrap();
    let decided = &units_of(&reply)[0];
    assert_eq!(decided.get_text("unit"), Some("build"));
    assert_eq!(decided.get_text("kept"), Some("ours"));
    assert_eq!(
        read(&fixture, "m", "/lib/i.js").as_deref(),
        Some("i, ours\n")
    );
    assert_eq!(
        read(&fixture, "m", "/p.tsbuildinfo").as_deref(),
        Some("p\n")
    );
    // As two units, each side's change stands.
    let apart = merge(&fixture, "apart", Some(bare(&["lib", "*.tsbuildinfo"]))).unwrap();
    assert!(units_of(&apart).is_empty());
    assert_eq!(
        read(&fixture, "apart", "/p.tsbuildinfo").as_deref(),
        Some("p, theirs\n")
    );
    fixture.cleanup();
}

#[test]
fn overlapping_units_belong_to_the_first_listed() {
    let fixture = seeded("f057-overlap");
    sides(
        &fixture,
        ("l", vec![write("/nm/lib/x", "x, ours\n")]),
        ("r", vec![write("/nm/a", "a, theirs\n")]),
    );
    // `nm` first: one unit both changed, theirs later.
    let first = merge(&fixture, "first", Some(bare(&["nm", "**/lib"]))).unwrap();
    assert_eq!(units_of(&first).len(), 1);
    assert_eq!(read(&fixture, "first", "/nm/lib/x").as_deref(), Some("x\n"));
    // `**/lib` first: each unit one side changed.
    let second = merge(&fixture, "second", Some(bare(&["**/lib", "nm"]))).unwrap();
    assert!(units_of(&second).is_empty());
    assert_eq!(
        read(&fixture, "second", "/nm/lib/x").as_deref(),
        Some("x, ours\n")
    );
    assert_eq!(
        read(&fixture, "second", "/nm/a").as_deref(),
        Some("a, theirs\n")
    );
    fixture.cleanup();
}

#[test]
fn a_new_directory_keeps_the_child_that_a_different_unit_won() {
    let fixture = seeded("f057-new-parent");
    let inner = "/pkg/inner.txt";
    sides(
        &fixture,
        ("l", vec![write(inner, "left\n")]),
        (
            "r",
            vec![write(inner, "right\n"), write("/pkg/drop", "drop\n")],
        ),
    );
    // The last write gives the directory to l, but r still wins inner.txt.
    let chmod = SdkValue::map([
        ("op", text("chmod")),
        ("path", text("/pkg")),
        ("mode", SdkValue::Int(0o700)),
    ]);
    fixture.apply("l", vec![chmod, write("/pkg/outer.txt", "outer\n")]);
    let reply = merge(&fixture, "split", Some(bare(&[inner, "/pkg"]))).unwrap();
    let units = units_of(&reply);
    assert_eq!(units.len(), 2, "{reply:?}");
    assert_eq!(units[0].get_text("unit"), Some(inner));
    assert_eq!(units[0].get_text("kept"), Some("theirs"));
    assert_eq!(units[1].get_text("unit"), Some("/pkg"));
    assert_eq!(units[1].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "split", inner).as_deref(), Some("right\n"));
    assert_eq!(
        read(&fixture, "split", "/pkg/outer.txt").as_deref(),
        Some("outer\n")
    );
    let merged = view(&fixture, reply.get_text("root").unwrap());
    assert!(under(&merged, "/pkg/drop").is_empty(), "{merged:?}");
    let directory = |tree: &[String]| {
        tree.iter()
            .find(|line| line.starts_with("/pkg "))
            .unwrap()
            .clone()
    };
    let ours = directory(&view(&fixture, &root_of(&fixture, "l")));
    assert!(ours.ends_with(" mode=700"), "{ours}");
    assert_eq!(directory(&merged), ours);
    // Reversing the rules gives the whole directory to l.
    let whole = merge(&fixture, "whole", Some(bare(&["/pkg", inner]))).unwrap();
    assert_eq!(units_of(&whole).len(), 1);
    assert_eq!(read(&fixture, "whole", inner).as_deref(), Some("left\n"));
    assert_eq!(read(&fixture, "l", inner).as_deref(), Some("left\n"));
    assert_eq!(read(&fixture, "r", inner).as_deref(), Some("right\n"));
    fixture.cleanup();
}

#[test]
fn a_new_directory_replacing_a_file_can_also_have_a_separate_unit() {
    let fixture = seeded("f057-replace-parent");
    let inner = "/top.txt/inner";
    sides(
        &fixture,
        ("r", vec![rm("/top.txt"), write(inner, "kept\n")]),
        (
            "l",
            vec![rm("/top.txt"), write("/top.txt/outer", "outer\n")],
        ),
    );
    let reply = merge(&fixture, "m", Some(bare(&[inner, "/top.txt"]))).unwrap();
    assert_eq!(units_of(&reply).len(), 1);
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "m", inner).as_deref(), Some("kept\n"));
    assert_eq!(
        read(&fixture, "m", "/top.txt/outer").as_deref(),
        Some("outer\n")
    );
    fixture.cleanup();
}

#[test]
fn a_required_directory_cannot_replace_a_winning_file() {
    let fixture = seeded("f057-required-parent");
    let inner = "/top.txt/inner";
    sides(
        &fixture,
        ("r", vec![rm("/top.txt"), write(inner, "kept\n")]),
        ("l", vec![write("/marker", "latest\n")]),
    );
    let outer = group("outer", &["/top.txt", "/marker"]);
    let rules = SdkValue::List(vec![text(inner), outer]);
    let refused = merge(&fixture, "m", Some(rules)).expect_err("a file cannot hold a child");
    assert_eq!(refused.code, "Conflict", "{refused:?}");
    let Some(SdkValue::List(conflicts)) = refused.detail.get("conflicts") else {
        panic!("{refused:?}");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].get_text("path"), Some("/top.txt"));
    assert_eq!(conflicts[0].get_text("kind"), Some("type"));
    assert_eq!(read(&fixture, "l", "/top.txt").as_deref(), Some("top\n"));
    assert_eq!(read(&fixture, "r", inner).as_deref(), Some("kept\n"));
    // The refused merge left the name free.
    fixture.fork("m");
    fixture.cleanup();
}

#[test]
fn a_truncated_conflict_reply_counts_each_blocked_directory_once() {
    const COUNT: usize = 101;
    let fixture = Fixture::new("f057-conflict-prefix", |source| {
        for i in 0..COUNT {
            let dir = source.join(format!("p{i:03}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("child"), "base\n").unwrap();
        }
        COUNT * 2
    });
    let mut files = Vec::new();
    let mut children = vec![write("/parent", "early")];
    files.push(write("/child", "early"));
    for i in 0..COUNT {
        let path = format!("/p{i:03}");
        files.push(rm(&path));
        files.push(write(&path, "file"));
        children.push(write(&format!("{path}/child"), "edited"));
    }
    sides(&fixture, ("l", files), ("r", children));
    fixture.apply("l", vec![write("/parent", "late")]);
    // Deleting the children takes the root's timestamp after the parents
    // become files. Make the child unit win after the final root change on l.
    fixture.apply("r", vec![write("/child", "latest")]);
    // Both walks can report the same path, once for the winning file
    // and once for the directory its winning child needs.
    for (name, branch, with) in [("lr", "l", "r"), ("rl", "r", "l")] {
        let refused = fixture
            .try_call(
                "branch.merge",
                vec![
                    ("branch", text(branch)),
                    ("with", text(with)),
                    ("name", text(name)),
                    ("units", bare(&["child", "/p*"])),
                ],
            )
            .unwrap_err();
        assert_eq!(refused.code, "Conflict");
        let detail = &refused.detail;
        assert_eq!(int(detail, "total"), COUNT as i64);
        assert!(detail.get_bool("conflictsTruncated"));
        let Some(SdkValue::List(paths)) = detail.get("paths") else {
            panic!("{detail:?}");
        };
        assert_eq!(paths.len(), 20);
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(*path, text(&format!("/p{i:03}")));
        }
        let Some(SdkValue::List(conflicts)) = detail.get("conflicts") else {
            panic!("{detail:?}");
        };
        // 16 KiB, charged 256 bytes and a five-byte path per record.
        assert_eq!(conflicts.len(), (16 * 1024) / (256 + 5));
        for (i, item) in conflicts.iter().enumerate() {
            assert_eq!(item.get_text("path").unwrap(), format!("/p{i:03}"));
            assert_eq!(item.get_text("kind"), Some("type"));
        }
        fixture.fork(name);
    }
    fixture.cleanup();
}

#[test]
fn a_winning_file_also_blocks_a_separate_child_in_an_existing_directory() {
    let fixture = seeded("f057-existing-parent");
    sides(
        &fixture,
        (
            "r",
            vec![write("/nm/inner", "kept\n"), write("/nm/drop", "drop\n")],
        ),
        ("l", vec![rm("/nm"), write("/nm", "file\n")]),
    );
    let refused = merge(&fixture, "split", Some(bare(&["/nm/inner", "/nm"])))
        .expect_err("the inner unit needs a directory");
    assert_eq!(refused.code, "Conflict");
    assert_eq!(refused.detail.get("paths"), Some(&bare(&["/nm"])));
    // A separate rule that retains no change must not block the replacement.
    let reply = merge(&fixture, "whole", Some(bare(&["/nm/a", "/nm"]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "whole", "/nm").as_deref(), Some("file\n"));
    fixture.cleanup();
}

#[test]
fn an_unchanged_file_is_still_required_when_its_group_wins() {
    let fixture = seeded("f057-group-parent");
    sides(
        &fixture,
        ("r", vec![write("/nm/drop", "drop\n")]),
        ("l", vec![rm("/nm"), write("/nm", "file\n")]),
    );
    fixture.apply("r", vec![write("/marker", "latest\n")]);
    // The marker gives r the entire group, including the original /nm/a.
    let inner = group("inner", &["/nm/a", "/marker"]);
    let rules = SdkValue::List(vec![inner, text("/nm")]);
    let refused = merge(&fixture, "m", Some(rules)).expect_err("a file cannot hold a group member");
    assert_eq!(refused.code, "Conflict");
    assert_eq!(refused.detail.get("paths"), Some(&bare(&["/nm"])));
    let units = units_of(&refused.detail);
    assert_eq!(units[0].get_text("kept"), Some("theirs"));
    assert_eq!(units[1].get_text("kept"), Some("ours"));
    fixture.cleanup();
}

#[test]
fn a_discarded_directory_restores_the_file_and_its_outside_link() {
    let fixture = seeded("f057-revert-link");
    sides(
        &fixture,
        (
            "r",
            vec![mv("/nm/a", "/moved_a"), write("/nm/a/drop", "drop\n")],
        ),
        ("l", vec![write("/nm/c", "latest\n")]),
    );
    let reply = merge(&fixture, "m", Some(bare(&["/nm/a/keep", "/nm"]))).unwrap();
    assert_eq!(int(&units_of(&reply)[0], "crossLinks"), 1);
    assert_eq!(read(&fixture, "m", "/nm/a").as_deref(), Some("a\n"));
    let merged = view(&fixture, reply.get_text("root").unwrap());
    let rows = under(&merged, "/nm/a");
    assert_eq!(rows.len(), 1, "{merged:?}");
    assert!(rows[0].ends_with(" link=/moved_a"), "{merged:?}");
    fixture.cleanup();
}

#[test]
fn a_new_directory_keeps_only_the_ancestors_of_excluded_paths() {
    let fixture = seeded("f057-new-exclusion");
    sides(
        &fixture,
        (
            "r",
            vec![
                write("/pkg/deep/keep", "kept\n"),
                write("/pkg/deep/drop", "drop\n"),
                write("/pkg/unused/drop", "drop\n"),
            ],
        ),
        ("l", vec![write("/pkg/outer", "outer\n")]),
    );
    let units = SdkValue::List(vec![group("tree", &["/pkg", "!/pkg/deep/keep"])]);
    let reply = merge(&fixture, "m", Some(units)).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("ours"));
    assert_eq!(
        read(&fixture, "m", "/pkg/deep/keep").as_deref(),
        Some("kept\n")
    );
    let merged = view(&fixture, reply.get_text("root").unwrap());
    assert!(under(&merged, "/pkg/deep/drop").is_empty(), "{merged:?}");
    assert!(under(&merged, "/pkg/unused").is_empty(), "{merged:?}");
    fixture.cleanup();
}

#[test]
fn a_deleted_directory_keeps_a_winning_groups_unchanged_member() {
    let fixture = seeded("f057-deleted-group");
    sides(
        &fixture,
        ("r", vec![write("/src/drop", "drop\n")]),
        ("l", vec![rm("/src")]),
    );
    fixture.apply("r", vec![write("/marker", "latest\n")]);
    let config = group("config", &["/src/s", "/marker"]);
    let reply = merge(
        &fixture,
        "m",
        Some(SdkValue::List(vec![config, text("/src")])),
    )
    .unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(units_of(&reply)[1].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "m", "/src/s").as_deref(), Some("1\n2\n3\n"));
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(under(&tree, "/src").len(), 2, "{tree:?}");
    fixture.cleanup();
}

#[test]
fn a_deleted_directory_keeps_a_winning_edit() {
    let fixture = seeded("f057-deleted-edit");
    sides(
        &fixture,
        ("r", vec![write("/src/drop", "drop\n")]),
        ("l", vec![rm("/src")]),
    );
    fixture.apply("r", vec![write("/src/s", "edited\n")]);
    let reply = merge(&fixture, "m", Some(bare(&["/src/s", "/src"]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(units_of(&reply)[1].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "m", "/src/s").as_deref(), Some("edited\n"));
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(under(&tree, "/src").len(), 2, "{tree:?}");
    fixture.cleanup();
}

#[test]
fn a_file_blocks_a_winning_child_added_only_on_the_other_side() {
    let fixture = seeded("f057-blocked-new");
    sides(
        &fixture,
        (
            "l",
            vec![
                rm("/src"),
                write("/src", "plain\n"),
                write("/marker", "L\n"),
            ],
        ),
        ("r", vec![write("/src/new", "R\n")]),
    );
    let config = group("config", &["/src/new", "/marker"]);
    let refused = merge(&fixture, "m", Some(SdkValue::List(vec![config]))).unwrap_err();
    assert_eq!(refused.code, "Conflict");
    assert_eq!(refused.detail.get("paths"), Some(&bare(&["/src"])));
    assert_eq!(
        units_of(&refused.detail)[0].get_text("kept"),
        Some("theirs")
    );
    fixture.fork("m");
    fixture.cleanup();
}

#[test]
fn an_excluded_edit_under_a_replacement_still_uses_lww() {
    let fixture = seeded("f057-excluded-lww");
    sides(
        &fixture,
        (
            "r",
            vec![write("/src/s", "earlier\n"), write("/src/t", "changed\n")],
        ),
        (
            "l",
            vec![
                rm("/src"),
                write("/src", "plain\n"),
                write("/.lww", "/src/s\n"),
            ],
        ),
    );
    let outer = group("outer", &["/src", "!/src/s"]);
    let reply = merge(&fixture, "m", Some(SdkValue::List(vec![outer]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "m", "/src").as_deref(), Some("plain\n"));
    let Some(SdkValue::List(lww)) = reply.get("lww") else {
        panic!("{reply:?}");
    };
    assert_eq!(lww.len(), 1);
    assert_eq!(lww[0].get_text("path"), Some("/src/s"));
    fixture.cleanup();
}

#[test]
fn a_deleted_file_leaves_room_for_an_independent_new_child() {
    let fixture = seeded("f057-deleted-file");
    let inner = "/top.txt/inner";
    sides(
        &fixture,
        ("r", vec![rm("/top.txt"), write(inner, "kept\n")]),
        ("l", vec![rm("/top.txt")]),
    );
    let rules = bare(&[inner, "/top.txt"]);
    let reply = merge(&fixture, "m", Some(rules.clone())).unwrap();
    assert_eq!(units_of(&reply).len(), 1);
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "m", inner).as_deref(), Some("kept\n"));
    fixture.apply("l", vec![write("/.lww", "/top.txt\n")]);
    merge(&fixture, "with-rule", Some(rules)).unwrap();
    assert_eq!(
        read(&fixture, "with-rule", inner).as_deref(),
        Some("kept\n")
    );
    let reply = merge(&fixture, "whole", Some(bare(&["/top.txt"]))).unwrap();
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert!(under(&tree, "/top.txt").is_empty(), "{tree:?}");
    fixture.cleanup();
}

#[test]
fn a_late_file_deletion_cannot_hide_a_winning_child_through_lww() {
    let fixture = seeded("f057-late-delete");
    let inner = "/top.txt/inner";
    sides(
        &fixture,
        (
            "l",
            vec![write("/marker", "earlier\n"), write("/.lww", "/top.txt\n")],
        ),
        ("r", vec![rm("/top.txt"), write(inner, "kept\n")]),
    );
    fixture.apply("l", vec![rm("/top.txt")]);
    let config = group("config", &[inner, "/marker"]);
    let reply = merge(&fixture, "m", Some(SdkValue::List(vec![config]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(read(&fixture, "m", inner).as_deref(), Some("kept\n"));
    fixture.cleanup();
}

#[test]
fn deleting_an_ancestor_still_checks_nested_file_replacements() {
    let fixture = seeded("f057-removed-ancestor");
    let child = "/src/s/child";
    sides(
        &fixture,
        ("r", vec![rm("/src/s"), write(child, "retained\n")]),
        ("l", vec![rm("/src"), write("/.lww", "/src/s\n")]),
    );
    let reply = merge(&fixture, "m", Some(bare(&[child, "/src"]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "m", child).as_deref(), Some("retained\n"));
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(under(&tree, "/src").len(), 3, "{tree:?}");
    fixture.cleanup();
}

#[test]
fn a_moved_directory_keeps_its_old_name_and_only_the_separate_new_child() {
    let fixture = seeded("f057-moved-parent");
    sides(
        &fixture,
        (
            "r",
            vec![mv("/nm/lib", "/pkg"), write("/pkg/inner", "kept\n")],
        ),
        ("l", vec![write("/pkg/outer", "outer\n")]),
    );
    let outer = group("outer", &["/pkg", "/nm/lib"]);
    let rules = SdkValue::List(vec![text("/pkg/inner"), outer]);
    let reply = merge(&fixture, "m", Some(rules)).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "m", "/nm/lib/x").as_deref(), Some("x\n"));
    assert_eq!(read(&fixture, "m", "/pkg/inner").as_deref(), Some("kept\n"));
    assert_eq!(
        read(&fixture, "m", "/pkg/outer").as_deref(),
        Some("outer\n")
    );
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(under(&tree, "/pkg").len(), 3, "{tree:?}");
    fixture.cleanup();
}

#[test]
fn a_restored_directory_preserves_the_deletion_time_of_excluded_children() {
    let fixture = seeded("f057-excluded-time");
    sides(
        &fixture,
        (
            "r",
            vec![write("/src/t", "earlier\n"), write("/src/drop", "drop\n")],
        ),
        ("l", vec![rm("/src"), write("/.lww", "/src/t\n")]),
    );
    fixture.apply("r", vec![write("/src/s", "latest\n")]);
    let outer = group("outer", &["/src", "!/src/t"]);
    let rules = SdkValue::List(vec![text("/src/s"), outer]);
    let reply = merge(&fixture, "m", Some(rules)).unwrap();
    let Some(SdkValue::List(lww)) = reply.get("lww") else {
        panic!("{reply:?}");
    };
    assert_eq!(lww.len(), 1);
    assert_eq!(lww[0].get_text("path"), Some("/src/t"));
    assert_eq!(lww[0].get_text("kept"), Some("ours"));
    assert_eq!(lww[0].get("deleted"), Some(&SdkValue::Bool(true)));
    assert_eq!(read(&fixture, "m", "/src/s").as_deref(), Some("latest\n"));
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(under(&tree, "/src").len(), 2, "{tree:?}");
    fixture.cleanup();
}

#[test]
fn a_move_outside_the_only_decided_group_keeps_the_winning_path() {
    let fixture = seeded("f057-only-lost-move");
    sides(
        &fixture,
        ("l", vec![mv("/src", "/dst"), write("/marker", "early\n")]),
        ("r", vec![write("/src/new", "kept\n")]),
    );
    let rules = SdkValue::List(vec![group("child", &["/src/new", "/marker"])]);
    let moved = view(&fixture, &root_of(&fixture, "l"));
    for (name, branch, with, winner) in [("lr", "l", "r", "theirs"), ("rl", "r", "l", "ours")] {
        let reply = fixture.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply).len(), 1);
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(winner));
        let tree = view(&fixture, reply.get_text("root").unwrap());
        assert_eq!(
            read(&fixture, name, "/src/new").as_deref(),
            Some("kept\n"),
            "{tree:?}"
        );
        assert_eq!(under(&tree, "/src").len(), 2, "{tree:?}");
        assert_eq!(under(&tree, "/dst"), under(&moved, "/dst"));
        assert!(under(&tree, "/marker").is_empty());
    }
    fixture.cleanup();
}

#[test]
fn a_surviving_lost_directory_keeps_the_time_of_an_excluded_deletion() {
    let fixture = seeded("f057-existing-excluded-time");
    // Each orientation loads /.lww from its own destination.
    sides(
        &fixture,
        (
            "r",
            vec![write("/.lww", "/src/t\n"), write("/src/t", "earlier\n")],
        ),
        ("l", vec![rm("/src/t"), write("/.lww", "/src/t\n")]),
    );
    fixture.apply("r", vec![write("/src/s", "latest\n")]);
    let rules = SdkValue::List(vec![group("outer", &["/src", "!/src/t"])]);
    for (name, branch, with, winner, deleter) in [
        ("lr", "l", "r", "theirs", "ours"),
        ("rl", "r", "l", "ours", "theirs"),
    ] {
        let reply = fixture.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(winner));
        assert_eq!(read(&fixture, name, "/src/s").as_deref(), Some("latest\n"));
        let Some(SdkValue::List(lww)) = reply.get("lww") else {
            panic!("{reply:?}")
        };
        assert_eq!(lww.len(), 1);
        assert_eq!(lww[0].get_text("path"), Some("/src/t"));
        assert_eq!(lww[0].get_text("kept"), Some(deleter), "{lww:?}");
        assert_eq!(lww[0].get("deleted"), Some(&SdkValue::Bool(true)));
        assert!(under(&view(&fixture, reply.get_text("root").unwrap()), "/src/t").is_empty());
    }
    fixture.cleanup();
}

#[test]
fn a_replacement_file_cannot_date_a_deletion_below_it() {
    let fixture = Fixture::new("f057-ancestor-file", |source| {
        fs::create_dir_all(source.join("p/d")).unwrap();
        fs::write(source.join("p/d/t"), "base").unwrap();
        fs::write(source.join("p/d/s"), "base").unwrap();
        fs::write(source.join(".lww"), "/p/d/t\n").unwrap();
        5
    });
    sides(
        &fixture,
        ("l", vec![rm("/p"), write("/p", "plain")]),
        ("r", vec![write("/p/d/t", "edit"), write("/p/d/s", "late")]),
    );
    // The nearest surviving directory predates the excluded edit. The
    // replacement file is newer, but cannot date any child's deletion.
    let at = 2_000_000_000;
    fixture.workspace_commit(
        "l",
        &[Change::Mtime("/", at + 10), Change::Mtime("/p", at + 30)],
        81,
        || {},
    );
    fixture.workspace_commit(
        "r",
        &[
            Change::Mtime("/p/d/t", at + 20),
            Change::Mtime("/p/d/s", at + 40),
        ],
        82,
        || {},
    );
    let rules = SdkValue::List(vec![group("outer", &["/p", "!/p/d/t"])]);
    for (name, branch, with, winner) in [("lr", "l", "r", "theirs"), ("rl", "r", "l", "ours")] {
        let reply = fixture.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(winner));
        assert_eq!(read(&fixture, name, "/p/d/t").as_deref(), Some("edit"));
        assert_eq!(read(&fixture, name, "/p/d/s").as_deref(), Some("late"));
        let Some(SdkValue::List(lww)) = reply.get("lww") else {
            panic!("{reply:?}")
        };
        assert_eq!(lww.len(), 1);
        assert_eq!(lww[0].get_text("path"), Some("/p/d/t"));
        assert_eq!(lww[0].get_text("kept"), Some(winner));
        assert_eq!(lww[0].get("deleted"), Some(&SdkValue::Bool(false)));
    }
    fixture.cleanup();
}

#[test]
fn a_recreated_directory_keeps_the_time_of_an_excluded_deletion() {
    let fixture = seeded("f057-recreated-excluded-time");
    // Each orientation loads /.lww from its own destination.
    sides(
        &fixture,
        (
            "r",
            vec![write("/.lww", "/src/t\n"), write("/src/t", "earlier\n")],
        ),
        ("l", vec![rm("/src"), write("/.lww", "/src/t\n")]),
    );
    fixture.apply("l", vec![write("/src/drop", "recreate\n")]);
    fixture.apply("r", vec![write("/src/s", "latest\n")]);
    let rules = SdkValue::List(vec![group("outer", &["/src", "!/src/t"])]);
    for (name, branch, with, winner, deleter) in [
        ("lr", "l", "r", "theirs", "ours"),
        ("rl", "r", "l", "ours", "theirs"),
    ] {
        let reply = fixture.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(winner));
        assert_eq!(read(&fixture, name, "/src/s").as_deref(), Some("latest\n"));
        assert_eq!(read(&fixture, name, "/src/drop"), None);
        let Some(SdkValue::List(lww)) = reply.get("lww") else {
            panic!("{reply:?}")
        };
        assert_eq!(lww.len(), 1);
        assert_eq!(lww[0].get_text("path"), Some("/src/t"));
        assert_eq!(lww[0].get_text("kept"), Some(deleter), "{lww:?}");
        assert_eq!(lww[0].get("deleted"), Some(&SdkValue::Bool(true)));
        assert!(under(&view(&fixture, reply.get_text("root").unwrap()), "/src/t").is_empty());
    }
    fixture.cleanup();
}

#[test]
fn nested_losing_moves_keep_only_directories_with_a_surviving_child() {
    let fixture = Fixture::new("f057-nested-lost-move", |source| {
        for d in ["a", "z"] {
            let path = source.join("src").join(d);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("keep"), d).unwrap();
        }
        5
    });
    sides(
        &fixture,
        ("l", vec![mv("/src", "/pkg")]),
        ("r", vec![write("/pkg/outer", "later\n")]),
    );
    let outer = group("outer", &["/src", "/pkg"]);
    let rules = SdkValue::List(vec![text("/pkg/z/keep"), outer]);
    let reply = merge(&fixture, "m", Some(rules)).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(read(&fixture, "m", "/src/a/keep").as_deref(), Some("a"));
    assert_eq!(read(&fixture, "m", "/src/z/keep").as_deref(), Some("z"));
    assert_eq!(read(&fixture, "m", "/pkg/z/keep").as_deref(), Some("z"));
    assert_eq!(
        read(&fixture, "m", "/pkg/outer").as_deref(),
        Some("later\n")
    );
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert!(under(&tree, "/pkg/a").is_empty(), "{tree:?}");
    fixture.cleanup();
}

#[test]
fn a_winning_directory_move_does_not_redirect_a_separate_new_child() {
    let fixture = seeded("f057-move-away");
    sides(
        &fixture,
        (
            "r",
            vec![write("/src/new", "kept\n"), write("/src/drop", "drop\n")],
        ),
        ("l", vec![mv("/src", "/dst"), write("/marker", "earlier\n")]),
    );
    fixture.apply("r", vec![write("/marker", "latest\n")]);
    let inner = group("inner", &["/src/new", "/marker"]);
    let outer = group("outer", &["/src", "/dst"]);
    let rules = SdkValue::List(vec![inner, outer]);
    let reply = merge(&fixture, "m", Some(rules)).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(units_of(&reply)[1].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "m", "/src/new").as_deref(), Some("kept\n"));
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(under(&tree, "/src").len(), 2, "{tree:?}");
    assert_eq!(
        under(&tree, "/dst"),
        under(&view(&fixture, &root_of(&fixture, "l")), "/dst")
    );
    fixture.cleanup();
}

#[test]
fn a_file_removed_at_its_old_name_on_both_sides_keeps_the_winning_bytes() {
    let fixture = seeded("f057-moved-value");
    let path = "/pkg/inner";
    sides(
        &fixture,
        ("r", vec![write("/pkg/drop", "drop\n"), mv("/src/s", path)]),
        (
            "l",
            vec![
                rm("/src/s"),
                write(path, "left\n"),
                write("/pkg/outer", "outer\n"),
            ],
        ),
    );
    fixture.apply("r", vec![write(path, "right\n")]);
    let outer = group("outer", &["/src/s", "/pkg"]);
    let rules = SdkValue::List(vec![text(path), outer]);
    let reply = merge(&fixture, "m", Some(rules)).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(units_of(&reply)[1].get_text("kept"), Some("ours"));
    assert_eq!(int(&units_of(&reply)[1], "crossLinks"), 0);
    assert_eq!(read(&fixture, "m", path).as_deref(), Some("right\n"));
    assert_eq!(
        read(&fixture, "m", "/pkg/outer").as_deref(),
        Some("outer\n")
    );
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert!(under(&tree, "/src/s").is_empty(), "{tree:?}");
    fixture.cleanup();
}

#[test]
fn an_excluded_addition_cannot_replace_a_file_that_won_its_unit() {
    let fixture = seeded("f057-kept-file");
    sides(
        &fixture,
        (
            "r",
            vec![rm("/top.txt"), write("/top.txt/inner", "child\n")],
        ),
        ("l", vec![write("/marker", "latest\n")]),
    );
    let unit = group("outer", &["/top.txt", "!/top.txt/inner", "/marker"]);
    let refused = merge(&fixture, "m", Some(SdkValue::List(vec![unit]))).unwrap_err();
    assert_eq!(refused.code, "Conflict");
    assert_eq!(refused.detail.get("paths"), Some(&bare(&["/top.txt"])));
    fixture.fork("m");
    fixture.cleanup();
}

#[test]
fn new_children_at_a_winning_move_destination_join_the_moved_contents() {
    let fixture = seeded("f057-move-to");
    let inner = "/dst/new";
    sides(
        &fixture,
        (
            "r",
            vec![write(inner, "new\n"), write("/dst/drop", "drop\n")],
        ),
        ("l", vec![mv("/src", "/dst")]),
    );
    let outer = group("outer", &["/src", "/dst"]);
    let rules = SdkValue::List(vec![text(inner), outer]);
    let reply = merge(&fixture, "m", Some(rules)).unwrap();
    assert_eq!(read(&fixture, "m", inner).as_deref(), Some("new\n"));
    assert_eq!(read(&fixture, "m", "/dst/s").as_deref(), Some("1\n2\n3\n"));
    assert_eq!(read(&fixture, "m", "/dst/t").as_deref(), Some("t\n"));
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(under(&tree, "/dst").len(), 4, "{tree:?}");
    assert!(under(&tree, "/src").is_empty(), "{tree:?}");
    fixture.cleanup();
}

#[test]
fn two_new_aliases_of_one_inode_cannot_take_opposite_edits() {
    let fixture = Fixture::new("f057-new-aliases", |source| {
        fs::write(source.join("old"), "base\n").unwrap();
        fs::hard_link(source.join("old"), source.join("common")).unwrap();
        fs::write(source.join(".lww"), "*\n").unwrap();
        3
    });
    sides(
        &fixture,
        (
            "l",
            vec![
                mv("/old", "/a"),
                write("/a", "left\n"),
                write("/mr", "early"),
            ],
        ),
        (
            "r",
            vec![
                mv("/old", "/b"),
                write("/b", "right\n"),
                write("/ml", "early"),
            ],
        ),
    );
    fixture.apply("l", vec![write("/ml", "late")]);
    fixture.apply("r", vec![write("/mr", "late")]);
    let rules = SdkValue::List(vec![group("a", &["/a", "/ml"]), group("b", &["/b", "/mr"])]);
    for (name, branch, with) in [("lr", "l", "r"), ("rl", "r", "l")] {
        let refusal = fixture
            .try_call(
                "branch.merge",
                vec![
                    ("branch", text(branch)),
                    ("with", text(with)),
                    ("name", text(name)),
                    ("units", rules.clone()),
                ],
            )
            .expect_err("two chosen aliases must conflict before .lww");
        assert_eq!(refusal.code, "Conflict");
        let Some(SdkValue::List(conflicts)) = refusal.detail.get("conflicts") else {
            panic!("{refusal:?}");
        };
        assert_eq!(int(&refusal.detail, "total"), 1);
        assert_eq!(conflicts[0].get_text("kind"), Some("content"));
        assert!(matches!(conflicts[0].get_text("path"), Some("/a" | "/b")));
        assert_eq!(refusal.detail.get("lww"), Some(&bare(&[])));
        fixture.fork(name);
    }
    assert_eq!(read(&fixture, "l", "/common").as_deref(), Some("left\n"));
    assert_eq!(read(&fixture, "r", "/common").as_deref(), Some("right\n"));
    fixture.cleanup();
}

#[test]
fn three_winning_aliases_report_the_same_inode_conflict_both_ways() {
    let fixture = Fixture::new("f057-three-aliases", |source| {
        fs::write(source.join("old"), "base").unwrap();
        for name in ["second", "common"] {
            fs::hard_link(source.join("old"), source.join(name)).unwrap();
        }
        fs::write(source.join(".lww"), "*\n").unwrap();
        4
    });
    sides(
        &fixture,
        (
            "l",
            vec![
                mv("/old", "/a"),
                mv("/second", "/b"),
                write("/a", "left"),
                write("/mr", "early"),
            ],
        ),
        (
            "r",
            vec![
                mv("/old", "/c"),
                write("/c", "right"),
                write("/ml", "early"),
            ],
        ),
    );
    fixture.apply("l", vec![write("/ml", "late")]);
    fixture.apply("r", vec![write("/mr", "late")]);
    let rules = SdkValue::List(vec![
        group("ab", &["/a", "/b", "/ml"]),
        group("c", &["/c", "/mr"]),
    ]);
    for (name, branch, with) in [("lr", "l", "r"), ("rl", "r", "l")] {
        let refusal = fixture
            .try_call(
                "branch.merge",
                vec![
                    ("branch", text(branch)),
                    ("with", text(with)),
                    ("name", text(name)),
                    ("units", rules.clone()),
                ],
            )
            .expect_err("opposing choices for one inode");
        assert_eq!(refusal.code, "Conflict");
        assert_eq!(int(&refusal.detail, "total"), 1);
        assert_eq!(refusal.detail.get("paths"), Some(&bare(&["/a"])));
        assert_eq!(refusal.detail.get("lww"), Some(&bare(&[])));
        fixture.fork(name);
    }
    fixture.cleanup();
}

#[test]
fn competing_units_cannot_assign_two_values_to_the_same_hard_link() {
    let fixture = seeded("f057-link-disagree");
    sides(
        &fixture,
        ("l", vec![write("/nm/hl", "left\n")]),
        ("r", vec![write("/nm/hl", "right\n")]),
    );
    fixture.apply("l", vec![write("/nm/a", "latest\n")]);
    let outer = group("outer", &["/nm", "/out/hl"]);
    let rules = SdkValue::List(vec![text("/nm/hl"), outer]);
    let refused = merge(&fixture, "m", Some(rules)).unwrap_err();
    assert_eq!(refused.code, "Conflict");
    assert_eq!(
        units_of(&refused.detail)[0].get_text("kept"),
        Some("theirs")
    );
    assert_eq!(units_of(&refused.detail)[1].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "l", "/out/hl").as_deref(), Some("left\n"));
    assert_eq!(read(&fixture, "r", "/out/hl").as_deref(), Some("right\n"));
    fixture.fork("m");
    fixture.cleanup();
}

#[test]
fn deleting_a_replaced_link_keeps_outside_edits() {
    let fixture = seeded("f057-link-removed");
    sides(
        &fixture,
        (
            "r",
            vec![
                rm("/nm/hl"),
                write("/nm/hl/drop", "drop\n"),
                write("/out/hl", "outside\n"),
            ],
        ),
        ("l", vec![rm("/nm/hl"), write("/nm/c", "latest\n")]),
    );
    let reply = merge(&fixture, "m", Some(bare(&["/nm/hl/keep", "/nm"]))).unwrap();
    assert_eq!(int(&units_of(&reply)[0], "crossLinks"), 0);
    assert_eq!(read(&fixture, "m", "/out/hl").as_deref(), Some("outside\n"));
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert!(under(&tree, "/nm/hl").is_empty(), "{tree:?}");
    fixture.cleanup();
}

#[test]
fn an_excluded_deletion_keeps_its_time_when_the_directory_loses() {
    let fixture = seeded("f057-time-rebuilt");
    sides(
        &fixture,
        ("r", vec![write("/src/t", "earlier\n")]),
        ("l", vec![rm("/src"), write("/.lww", "/src/t\n")]),
    );
    fixture.apply("r", vec![write("/src/s", "latest\n")]);
    let outer = group("outer", &["/src", "!/src/t"]);
    let reply = merge(&fixture, "m", Some(SdkValue::List(vec![outer]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(read(&fixture, "m", "/src/s").as_deref(), Some("latest\n"));
    let Some(SdkValue::List(lww)) = reply.get("lww") else {
        panic!("{reply:?}");
    };
    assert_eq!(lww[0].get_text("kept"), Some("ours"));
    assert_eq!(lww[0].get("deleted"), Some(&SdkValue::Bool(true)));
    assert!(under(&view(&fixture, reply.get_text("root").unwrap()), "/src/t").is_empty());
    fixture.cleanup();
}

#[test]
fn a_replaced_source_and_destination_do_not_redirect_the_inner_unit() {
    let fixture = seeded("f057-replaced-move");
    sides(
        &fixture,
        (
            "r",
            vec![write("/src/new", "kept\n"), write("/src/drop", "drop\n")],
        ),
        (
            "l",
            vec![
                rm("/lib"),
                mv("/src", "/lib"),
                write("/src/fresh", "fresh\n"),
                write("/marker", "earlier\n"),
            ],
        ),
    );
    fixture.apply("r", vec![write("/marker", "latest\n")]);
    let inner = group("inner", &["/src/new", "/marker"]);
    let outer = group("outer", &["/src", "/lib"]);
    let reply = merge(&fixture, "m", Some(SdkValue::List(vec![inner, outer]))).unwrap();
    assert_eq!(read(&fixture, "m", "/src/new").as_deref(), Some("kept\n"));
    assert_eq!(
        read(&fixture, "m", "/src/fresh").as_deref(),
        Some("fresh\n")
    );
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(
        under(&tree, "/lib"),
        under(&view(&fixture, &root_of(&fixture, "l")), "/lib")
    );
    assert_eq!(under(&tree, "/src").len(), 3, "{tree:?}");
    fixture.cleanup();
}

#[test]
fn moving_a_directory_out_of_a_deleted_ancestor_keeps_the_inner_path() {
    let fixture = seeded("f057-nested-move");
    sides(
        &fixture,
        (
            "r",
            vec![write("/nm/lib/new", "kept\n"), write("/nm/drop", "drop\n")],
        ),
        (
            "l",
            vec![
                mv("/nm/lib", "/dst"),
                rm("/nm"),
                write("/marker", "earlier\n"),
            ],
        ),
    );
    fixture.apply("r", vec![write("/marker", "latest\n")]);
    let inner = group("inner", &["/nm/lib/new", "/marker"]);
    let outer = group("outer", &["/nm", "/dst"]);
    let reply = merge(&fixture, "m", Some(SdkValue::List(vec![inner, outer]))).unwrap();
    assert_eq!(
        read(&fixture, "m", "/nm/lib/new").as_deref(),
        Some("kept\n")
    );
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(
        under(&tree, "/dst"),
        under(&view(&fixture, &root_of(&fixture, "l")), "/dst")
    );
    assert_eq!(under(&tree, "/nm").len(), 3, "{tree:?}");
    fixture.cleanup();
}

#[test]
fn removing_one_name_does_not_hide_competing_hard_link_decisions() {
    let fixture = seeded("f057-link-split");
    sides(
        &fixture,
        ("l", vec![write("/nm/hl", "left\n")]),
        ("r", vec![rm("/nm/hl"), write("/out/hl", "right\n")]),
    );
    fixture.apply("l", vec![write("/nm/a", "latest\n")]);
    let refused = merge(&fixture, "m", Some(bare(&["/out/hl", "/nm"]))).unwrap_err();
    assert_eq!(refused.code, "Conflict");
    assert_eq!(
        units_of(&refused.detail)[0].get_text("kept"),
        Some("theirs")
    );
    assert_eq!(units_of(&refused.detail)[1].get_text("kept"), Some("ours"));
    fixture.fork("m");
    fixture.cleanup();
}

// The file existed before its directory moved. The first unit chooses the
// moved file, while the second keeps the old directory from the peer.
fn winning_child_of_a_losing_move(with_lww: bool) {
    let tag = if with_lww {
        "f057-move-lww"
    } else {
        "f057-move-child"
    };
    let fixture = Fixture::new(tag, |source| {
        fs::create_dir(source.join("old")).unwrap();
        for path in ["old/f", "inner", "outer"] {
            fs::write(source.join(path), "base").unwrap();
        }
        if with_lww {
            fs::write(source.join(".lww"), "/new/f\n/old/f\n").unwrap();
        }
        4 + usize::from(with_lww)
    });
    sides(
        &fixture,
        (
            "l",
            vec![
                mv("/old", "/new"),
                write("/new/f", "selected"),
                write("/inner", "l"),
                write("/outer", "l"),
            ],
        ),
        (
            "r",
            vec![
                write("/old/f", "other"),
                write("/inner", "r"),
                write("/outer", "r"),
            ],
        ),
    );
    // The peer's directory time would beat the file in an ordinary
    // modify/delete decision. Neither ordinary merge nor .lww gets a vote.
    fixture.workspace_commit("l", &[Change::Mtime("/inner", 2_100_000_000)], 10, || {});
    fixture.workspace_commit("r", &[Change::Mtime("/outer", 2_100_000_000)], 11, || {});
    fixture.workspace_commit(
        "r",
        &[
            Change::Mtime("/", 2_050_000_000),
            Change::Mtime("/old", 2_050_000_000),
        ],
        12,
        || {},
    );
    let rules = SdkValue::List(vec![
        group("inner", &["/old/f", "/new/f", "/inner"]),
        group("outer", &["/old", "/new", "/outer"]),
    ]);
    for (name, branch, with, child, parent) in [
        ("lr", "l", "r", "ours", "theirs"),
        ("rl", "r", "l", "theirs", "ours"),
    ] {
        let reply = fixture.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(child));
        assert_eq!(units_of(&reply)[1].get_text("kept"), Some(parent));
        assert_eq!(read(&fixture, name, "/new/f").as_deref(), Some("selected"));
        let tree = view(&fixture, reply.get_text("root").unwrap());
        assert!(under(&tree, "/old/f").is_empty(), "{tree:?}");
        assert_eq!(under(&tree, "/old").len(), 1, "{tree:?}");
        assert_eq!(reply.get("lww"), Some(&SdkValue::List(Vec::new())));
    }
    fixture.cleanup();
}

#[test]
fn a_winning_child_survives_its_parents_losing_move() {
    winning_child_of_a_losing_move(false);
}

#[test]
fn lww_cannot_delete_a_winning_child_of_a_losing_move() {
    winning_child_of_a_losing_move(true);
}

#[test]
fn a_winning_move_keeps_an_unchanged_file_the_peer_deleted() {
    let fixture = seeded("f057-move-unchanged");
    sides(
        &fixture,
        (
            "l",
            vec![
                mv("/src", "/dst"),
                rm("/dst/t"),
                write("/outer", "l"),
                write("/inner", "l"),
            ],
        ),
        (
            "r",
            vec![
                rm("/src/s"),
                write("/src/t", "edited"),
                write("/outer", "r"),
                write("/inner", "r"),
            ],
        ),
    );
    fixture.apply("l", vec![write("/outer", "latest")]);
    let rules = SdkValue::List(vec![
        group("inner", &["/src/t", "/dst/t", "/inner"]),
        group("outer", &["/src", "/dst", "/outer"]),
    ]);
    for (name, branch, with, child, parent) in [
        ("lr", "l", "r", "theirs", "ours"),
        ("rl", "r", "l", "ours", "theirs"),
    ] {
        let reply = fixture.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(child));
        assert_eq!(units_of(&reply)[1].get_text("kept"), Some(parent));
        assert_eq!(read(&fixture, name, "/dst/s").as_deref(), Some("1\n2\n3\n"));
        assert_eq!(read(&fixture, name, "/src/t").as_deref(), Some("edited"));
        let tree = view(&fixture, reply.get_text("root").unwrap());
        assert_eq!(under(&tree, "/src").len(), 2, "{tree:?}");
        assert_eq!(under(&tree, "/dst").len(), 2, "{tree:?}");
    }
    fixture.cleanup();
}

#[test]
fn a_move_winning_the_only_unit_keeps_its_destination() {
    for occupied in [true, false] {
        let fixture = Fixture::new(
            if occupied {
                "f057-overwrite"
            } else {
                "f057-new-destination"
            },
            |source| {
                fs::write(source.join("c"), "2").unwrap();
                if occupied {
                    fs::write(source.join("d"), "0").unwrap();
                    2
                } else {
                    1
                }
            },
        );
        let mut changes = Vec::new();
        if occupied {
            changes.push(rm("/d"));
        }
        changes.extend([mv("/c", "/d"), write("/d", "0")]);
        sides(
            &fixture,
            ("l", vec![rm("/c"), write("/d", "1")]),
            ("r", changes),
        );
        for (name, branch, with, winner) in [("lr", "l", "r", "theirs"), ("rl", "r", "l", "ours")] {
            let reply = fixture.call(
                "branch.merge",
                vec![
                    ("branch", text(branch)),
                    ("with", text(with)),
                    ("name", text(name)),
                    ("units", bare(&["/d"])),
                ],
            );
            assert_eq!(units_of(&reply)[0].get_text("kept"), Some(winner));
            assert_eq!(read(&fixture, name, "/d").as_deref(), Some("0"));
            let tree = view(&fixture, reply.get_text("root").unwrap());
            assert!(under(&tree, "/c").is_empty(), "{tree:?}");
        }
        fixture.cleanup();
    }
}

#[test]
fn a_winning_file_moved_to_the_root_keeps_its_edits() {
    let fixture = seeded("f057-move-root");
    sides(
        &fixture,
        ("r", vec![mv("/src/s", "/x")]),
        ("l", vec![rm("/src/s"), write("/x", "left\n")]),
    );
    fixture.apply("r", vec![write("/x", "right\n")]);
    let reply = merge(&fixture, "m", Some(bare(&["/x", "/src/s"]))).unwrap();
    assert_eq!(read(&fixture, "m", "/x").as_deref(), Some("right\n"));
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert!(under(&tree, "/src/s").is_empty(), "{tree:?}");
    fixture.cleanup();
}

// Both sides move the same inode to the same destination. Reverting the
// losing name must not turn the selected edit into a modify/delete decision.
fn matching_moves(with_lww: bool) {
    let label = if with_lww {
        "f057-both-lww"
    } else {
        "f057-both"
    };
    let f = Fixture::new(label, |src| {
        fs::create_dir(src.join("src")).unwrap();
        fs::write(src.join("src/s"), "base").unwrap();
        if with_lww {
            fs::write(src.join(".lww"), "*\n").unwrap();
        }
        2 + usize::from(with_lww)
    });
    let edits = |bytes: &str| {
        vec![
            mv("/src", "/dst"),
            write("/dst/s", bytes),
            write("/outer", bytes),
        ]
    };
    sides(&f, ("l", edits("left")), ("r", edits("right")));
    // The left unit wins, but an ordinary deletion on the right would
    // beat the left file's timestamp.
    f.workspace_commit("l", &[Change::Mtime("/outer", 2_100_000_000)], 10, || {});
    f.workspace_commit(
        "r",
        &[
            Change::Mtime("/", 2_050_000_000),
            Change::Mtime("/dst", 2_050_000_000),
        ],
        11,
        || {},
    );
    let rules = SdkValue::List(vec![group("all", &["/src", "/dst", "/outer"])]);
    for (name, branch, with, left) in [("lr", "l", "r", "ours"), ("rl", "r", "l", "theirs")] {
        let reply = f.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(left));
        assert_eq!(read(&f, name, "/dst/s").as_deref(), Some("left"));
        let tree = view(&f, reply.get_text("root").unwrap());
        assert!(under(&tree, "/src").is_empty(), "{tree:?}");
        assert_eq!(under(&tree, "/dst").len(), 2, "{tree:?}");
        assert_eq!(reply.get("lww"), Some(&bare(&[])));
    }
    f.cleanup();
}

#[test]
fn matching_directory_moves_keep_the_winning_edit() {
    matching_moves(false);
}

#[test]
fn matching_directory_moves_keep_the_winning_edit_before_lww() {
    matching_moves(true);
}

// Each lost path restores the base serial of the other winning path.
// Check both path orders, including the files beneath swapped directories.
fn swapped_names(directories: bool) {
    let label = if directories {
        "f057-swap-dirs"
    } else {
        "f057-swap-files"
    };
    let (a, b) = if directories {
        ("/a/f", "/b/f")
    } else {
        ("/a", "/b")
    };
    let f = Fixture::new(label, |src| {
        for path in [a, b] {
            let path = src.join(&path[1..]);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "base").unwrap();
        }
        if directories {
            4
        } else {
            2
        }
    });
    let swap = |first: &str, second: &str| {
        vec![
            mv("/a", "/temp"),
            mv("/b", "/a"),
            mv("/temp", "/b"),
            write(a, first),
            write(b, second),
            write("/pick-a", first),
            write("/pick-b", second),
        ]
    };
    sides(&f, ("l", swap("la", "lb")), ("r", swap("ra", "rb")));
    f.apply("l", vec![write("/pick-a", "left")]);
    f.apply("r", vec![write("/pick-b", "right")]);
    let rules = SdkValue::List(vec![
        group("a", &["/a", "/pick-a"]),
        group("b", &["/b", "/pick-b"]),
    ]);
    for (name, branch, with, left, right) in [
        ("lr", "l", "r", "ours", "theirs"),
        ("rl", "r", "l", "theirs", "ours"),
    ] {
        let reply = f.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(left));
        assert_eq!(units_of(&reply)[1].get_text("kept"), Some(right));
        assert_eq!(read(&f, name, a).as_deref(), Some("la"));
        assert_eq!(read(&f, name, b).as_deref(), Some("rb"));
        assert_eq!(reply.get("lww"), Some(&bare(&[])));
    }
    f.cleanup();
}

#[test]
fn swapped_files_keep_separately_selected_bytes() {
    swapped_names(false);
}

#[test]
fn swapped_directories_keep_separately_selected_bytes() {
    swapped_names(true);
}

#[test]
fn a_move_cannot_assign_conflicting_edits_to_one_inode() {
    let fixture = seeded("f057-moved-edits");
    sides(
        &fixture,
        ("r", vec![write("/src/drop", "drop\n")]),
        ("l", vec![mv("/src", "/dst"), write("/dst/s", "left\n")]),
    );
    fixture.apply("r", vec![write("/src/s", "right\n")]);
    let outer = group("outer", &["/src", "/dst"]);
    let rules = SdkValue::List(vec![text("/src/s"), outer]);
    let refused = merge(&fixture, "m", Some(rules)).unwrap_err();
    assert_eq!(refused.code, "Conflict");
    assert_eq!(
        units_of(&refused.detail)[0].get_text("kept"),
        Some("theirs")
    );
    assert_eq!(units_of(&refused.detail)[1].get_text("kept"), Some("ours"));
    fixture.fork("m");
    fixture.cleanup();
}

#[test]
fn renaming_one_link_cannot_hide_competing_unit_decisions() {
    let fixture = seeded("f057-move-linked");
    sides(
        &fixture,
        (
            "r",
            vec![mv("/nm/hl", "/moved"), write("/moved", "right\n")],
        ),
        ("l", vec![write("/out/hl", "left\n")]),
    );
    fixture.apply("r", vec![write("/marker", "latest\n")]);
    let inner = group("inner", &["/nm/hl", "/moved", "/marker"]);
    let rules = SdkValue::List(vec![inner, text("/out/hl")]);
    let refused = merge(&fixture, "m", Some(rules)).unwrap_err();
    assert_eq!(refused.code, "Conflict");
    assert_eq!(
        units_of(&refused.detail)[0].get_text("kept"),
        Some("theirs")
    );
    assert_eq!(units_of(&refused.detail)[1].get_text("kept"), Some("ours"));
    fixture.fork("m");
    fixture.cleanup();
}

#[test]
fn a_hard_link_across_the_boundary_takes_the_units_value() {
    let fixture = seeded("f057-link");
    // Ours edits the file through its outside name; theirs wins the unit.
    sides(
        &fixture,
        ("l", vec![write("/out/hl", "edited outside\n")]),
        ("r", vec![write("/nm/a", "a, theirs\n")]),
    );
    let left = read(&fixture, "l", "/nm/hl");
    println!("F057_LINK inside name on ours: {left:?}");
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    if left.as_deref() == Some("edited outside\n") {
        // The edit reached the inside name: the unit's decision sets the
        // serial's value everywhere, and reports the link.
        let decided = &units_of(&reply)[0];
        assert_eq!(decided.get_text("kept"), Some("theirs"));
        assert_eq!(int(decided, "crossLinks"), 1, "{reply:?}");
        assert_eq!(read(&fixture, "m", "/nm/hl").as_deref(), Some("linked\n"));
        assert_eq!(read(&fixture, "m", "/out/hl").as_deref(), Some("linked\n"));
    } else {
        // The write replaced the outside name: no shared serial is left.
        assert!(units_of(&reply).is_empty(), "{reply:?}");
        assert_eq!(
            read(&fixture, "m", "/out/hl").as_deref(),
            Some("edited outside\n")
        );
    }
    fixture.cleanup();
}

#[test]
fn units_come_before_lww_rules_which_still_apply_outside() {
    let fixture = Fixture::new("f057-lww", |source| {
        fs::create_dir(source.join("nm")).unwrap();
        fs::write(source.join(".lww"), "*.gen\n").unwrap();
        fs::write(source.join("nm/x.gen"), "x\n").unwrap();
        fs::write(source.join("nm/y"), "y\n").unwrap();
        fs::write(source.join("out.gen"), "o\n").unwrap();
        5
    });
    sides(
        &fixture,
        ("r", vec![write("/out.gen", "o, theirs\n")]),
        (
            "l",
            vec![
                write("/nm/x.gen", "x, ours\n"),
                write("/out.gen", "o, ours\n"),
            ],
        ),
    );
    // Theirs changes the unit last.
    fixture.apply("r", vec![write("/nm/y", "y, theirs\n")]);
    let reply = merge(&fixture, "m", Some(bare(&["nm"]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(read(&fixture, "m", "/nm/x.gen").as_deref(), Some("x\n"));
    // Outside the unit the rule decided, newer wins.
    assert_eq!(
        read(&fixture, "m", "/out.gen").as_deref(),
        Some("o, ours\n")
    );
    let lww = match reply.get("lww") {
        Some(SdkValue::List(lww)) => lww,
        other => panic!("lww: {other:?}"),
    };
    assert_eq!(lww.len(), 1, "{reply:?}");
    assert_eq!(lww[0].get_text("path"), Some("/out.gen"));
    fixture.cleanup();
}

#[test]
fn a_long_unit_list_is_truncated_by_its_byte_window() {
    const UNITS: usize = 60;
    let fixture = Fixture::new("f057-window", |source| {
        for unit in 0..UNITS {
            fs::write(source.join(format!("u{unit:02}")), "base\n").unwrap();
        }
        UNITS
    });
    let edits = |side: &str| -> Vec<SdkValue> {
        (0..UNITS)
            .map(|unit| write(&format!("/u{unit:02}"), format!("{side}\n")))
            .collect()
    };
    sides(&fixture, ("l", edits("ours")), ("r", edits("theirs")));
    let units = SdkValue::List(
        (0..UNITS)
            .map(|unit| {
                group(
                    &format!("{unit:02}{}", "n".repeat(300)),
                    &[&format!("/u{unit:02}")],
                )
            })
            .collect(),
    );
    let reply = merge(&fixture, "m", Some(units)).unwrap();
    assert_eq!(reply.get("unitsTruncated"), Some(&SdkValue::Bool(true)));
    let listed = units_of(&reply).len();
    assert!(listed > 0 && listed < UNITS, "{listed} listed");
    assert_eq!(read(&fixture, "m", "/u07").as_deref(), Some("theirs\n"));
    fixture.cleanup();
}

#[test]
fn malformed_units_are_refused_before_any_work() {
    let fixture = seeded("f057-admission");
    sides(
        &fixture,
        ("l", vec![write("/nm/a", "l\n")]),
        ("r", vec![write("/nm/b", "r\n")]),
    );
    for units in [
        bare(&[""]),
        bare(&["#nm"]),
        bare(&["nm", "nm"]),
        SdkValue::List(vec![group("", &["nm"])]),
        SdkValue::List(vec![group("g", &[])]),
        SdkValue::List(vec![SdkValue::Int(1)]),
        text("nm"),
    ] {
        let refused = merge(&fixture, "m", Some(units.clone())).expect_err("refused");
        assert!(
            format!("{refused:?}").contains("InvalidInput"),
            "{units:?}: {refused:?}"
        );
    }
    assert!(
        read(&fixture, "m", "/nm/a").is_none(),
        "nothing was created"
    );
    fixture.cleanup();
}

#[test]
fn units_that_decide_nothing_keep_the_merged_tree_and_stamp() {
    let fixture = seeded("f057-golden");
    sides(
        &fixture,
        (
            "l",
            vec![write("/src/s", "1, ours\n2\n3\n"), mv("/nm/a", "/nm/a2")],
        ),
        (
            "r",
            vec![write("/src/s", "1\n2\n3, theirs\n"), rm("/top.txt")],
        ),
    );
    let plain = merge(&fixture, "plain", None).unwrap();
    for (name, units) in [
        ("empty", SdkValue::List(Vec::new())),
        ("unmatched", bare(&["absent"])),
        ("one-sided", bare(&["nm"])),
    ] {
        let reply = merge(&fixture, name, Some(units)).unwrap();
        assert_eq!(
            comparable_merge(&fixture, &reply, "/src/s"),
            comparable_merge(&fixture, &plain, "/src/s"),
            "{name}"
        );
    }
    let merged = view(&fixture, plain.get_text("root").unwrap());
    assert!(!outside(&merged, "/nm").is_empty());
    fixture.cleanup();
}

// The unit selects just one file in each swapped directory. The second
// winner has the moved bytes unchanged, not the old bytes at that path.
fn swapped_parents(with_lww: bool) {
    let f = Fixture::new(
        if with_lww {
            "f057-leaf-lww"
        } else {
            "f057-leaf"
        },
        |src| {
            for i in 0..2 {
                fs::create_dir(src.join(format!("d{i}"))).unwrap();
                for j in 0..2 {
                    fs::write(src.join(format!("d{i}/f{j}")), format!("base-{i}-{j}")).unwrap();
                }
            }
            if with_lww {
                fs::write(src.join(".lww"), "*\n").unwrap();
            }
            6 + usize::from(with_lww)
        },
    );
    let swap = |side: &str| {
        vec![
            mv("/d0", "/hold"),
            mv("/d1", "/d0"),
            mv("/hold", "/d1"),
            write("/clock0", side),
            write("/clock1", side),
        ]
    };
    let mut left = swap("l");
    left.extend([write("/d0/f0", "a0"), write("/d1/f0", "a1")]);
    sides(&f, ("l", left), ("r", swap("r")));
    f.apply("l", vec![write("/clock0", "left wins")]);
    f.apply("r", vec![write("/clock1", "right wins")]);
    let rules = SdkValue::List(vec![
        group("g0", &["/d0/f0", "/clock0"]),
        group("g1", &["/d1/f0", "/clock1"]),
    ]);
    for (name, branch, with, first, second) in [
        ("lr", "l", "r", "ours", "theirs"),
        ("rl", "r", "l", "theirs", "ours"),
    ] {
        let reply = f.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(first));
        assert_eq!(units_of(&reply)[1].get_text("kept"), Some(second));
        for (path, expected) in [
            ("/d0/f0", "a0"),
            ("/d1/f0", "base-0-0"),
            ("/d0/f1", "base-1-1"),
            ("/d1/f1", "base-0-1"),
        ] {
            assert_eq!(read(&f, name, path).as_deref(), Some(expected), "{path}");
        }
        assert_eq!(reply.get("lww"), Some(&bare(&[])));
    }
    f.cleanup();
}

#[test]
fn agreed_moves_keep_leaf_choices() {
    swapped_parents(false);
}

#[test]
fn agreed_moves_keep_leaf_choices_before_lww() {
    swapped_parents(true);
}

// Both names must still refer to one inode, including when an alias is
// outside the moved directory.
fn moved_alias(with_lww: bool, outside: bool) {
    let label = match (with_lww, outside) {
        (true, true) => "f057-alias-out",
        (true, false) => "f057-alias-lww",
        _ => "f057-alias",
    };
    let alias = if outside { "/alias" } else { "/dst/alias" };
    let f = Fixture::new(label, |src| {
        fs::create_dir(src.join("src")).unwrap();
        fs::write(src.join("src/f0"), "base").unwrap();
        fs::hard_link(
            src.join("src/f0"),
            src.join(if outside { "alias" } else { "src/alias" }),
        )
        .unwrap();
        if with_lww {
            fs::write(src.join(".lww"), "*\n").unwrap();
        }
        3 + usize::from(with_lww)
    });
    let edits = |bytes: &str| {
        vec![
            mv("/src", "/dst"),
            write("/dst/f0", bytes),
            write("/marker", bytes),
        ]
    };
    sides(&f, ("l", edits("left")), ("r", edits("right")));
    f.apply("l", vec![write("/marker", "latest")]);
    let rules = SdkValue::List(vec![group("all", &["/src", "/dst", "/marker"])]);
    for (name, branch, with, winner) in [("lr", "l", "r", "ours"), ("rl", "r", "l", "theirs")] {
        let reply = f.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", rules.clone()),
            ],
        );
        assert_eq!(units_of(&reply)[0].get_text("kept"), Some(winner));
        let inode = |path| {
            let stat = f.call(
                "file.stat",
                vec![("branch", text(name)), ("path", text(path))],
            );
            int(&stat, "inode")
        };
        assert_eq!(read(&f, name, "/dst/f0").as_deref(), Some("left"));
        assert_eq!(read(&f, name, alias).as_deref(), Some("left"));
        assert_eq!(inode("/dst/f0"), inode(alias));
        let tree = view(&f, reply.get_text("root").unwrap());
        assert!(under(&tree, "/src").is_empty(), "{tree:?}");
        assert_eq!(reply.get("lww"), Some(&bare(&[])));
    }
    f.cleanup();
}

#[test]
fn agreed_moves_keep_both_link_names() {
    moved_alias(false, false);
}

#[test]
fn agreed_moves_keep_both_link_names_before_lww() {
    moved_alias(true, false);
}

#[test]
fn agreed_moves_keep_the_link_outside_the_directory() {
    moved_alias(true, true);
}

#[test]
fn overlapping_file_cycles_still_revert_by_name() {
    let f = Fixture::new("f057-files-cycle", |src| {
        for name in ["a", "b", "c"] {
            fs::write(src.join(name), name).unwrap();
        }
        3
    });
    let mut left = vec![
        mv("/a", "/tmp"),
        mv("/b", "/a"),
        mv("/c", "/b"),
        mv("/tmp", "/c"),
    ];
    let mut right = vec![mv("/b", "/tmp"), mv("/c", "/b"), mv("/tmp", "/c")];
    left.extend([write("/a", "lb"), write("/b", "lc"), write("/c", "la")]);
    right.extend([write("/a", "ra"), write("/b", "rc"), write("/c", "rb")]);
    sides(&f, ("l", left), ("r", right));
    for (name, branch, with, winner) in [("lr", "l", "r", "theirs"), ("rl", "r", "l", "ours")] {
        let reply = f.call(
            "branch.merge",
            vec![
                ("branch", text(branch)),
                ("with", text(with)),
                ("name", text(name)),
                ("units", bare(&["/a", "/b", "/c"])),
            ],
        );
        assert_eq!(units_of(&reply).len(), 3);
        for unit in units_of(&reply) {
            assert_eq!(unit.get_text("kept"), Some(winner));
        }
        for (path, expected) in [("/a", "ra"), ("/b", "rc"), ("/c", "rb")] {
            assert_eq!(read(&f, name, path).as_deref(), Some(expected));
        }
        assert_eq!(reply.get("lww"), Some(&bare(&[])));
    }
    f.cleanup();
}
