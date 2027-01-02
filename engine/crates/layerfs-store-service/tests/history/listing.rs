//! The 2.0 history calls' Store methods (call surface F-hist): Branch pages
//! by name with prefixes, a Commit list pinned to where it started, Commit
//! ids by prefix in one Store call, `commit.diff`'s default sides, its path
//! scope and pinned pages, a merge into an existing Branch and a publish of
//! a named Commit.
use crate::support;

use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use support::{items, write, Fixture};

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn seeded(label: &str) -> Fixture {
    Fixture::new(label, |source| {
        fs::create_dir_all(source.join("dir")).unwrap();
        fs::write(source.join("a.txt"), b"one\n").unwrap();
        fs::write(source.join("dir/b.txt"), b"bee\n").unwrap();
        3
    })
}

fn texts<'a>(value: &'a SdkValue, key: &str) -> Vec<&'a str> {
    items(value)
        .iter()
        .map(|item| item.get_text(key).unwrap_or("<none>"))
        .collect()
}

/// A Branch's head Commit, or main's head publication.
fn head(fixture: &Fixture, branch: &str) -> String {
    let listed = fixture.call("branch.list", vec![("name", t(branch))]);
    items(&listed)[0].get_text("commit").unwrap().to_owned()
}

fn refused(fixture: &Fixture, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkRefusal {
    match fixture.try_call(method, fields) {
        Ok(value) => panic!("{method} answered {value:?}"),
        Err(refusal) => refusal,
    }
}

fn branch_page(fixture: &Fixture, fields: Vec<(&str, SdkValue)>) -> (Vec<String>, SdkValue) {
    let page = fixture.call("branch.list", fields);
    let names = texts(&page, "branch").into_iter().map(str::to_owned);
    (
        names.collect(),
        page.get("next").cloned().unwrap_or_default(),
    )
}

#[test]
fn branches_page_by_name_with_a_prefix_and_an_excluded_prefix() {
    let fixture = seeded("history-branch-pages");
    for name in ["dsh.a", "dsh.b", "dsh.c", "dsh.x.1", "other"] {
        fixture.fork(name);
    }
    // every Branch, main among them, in name order
    let (all, next) = branch_page(&fixture, vec![]);
    assert_eq!(all, ["dsh.a", "dsh.b", "dsh.c", "dsh.x.1", "main", "other"]);
    assert_eq!(next, SdkValue::Null);
    // a prefix, two at a time: each page starts after the last name
    let mut paged = Vec::new();
    let mut after = SdkValue::Null;
    for _ in 0..4 {
        let (names, next) = branch_page(
            &fixture,
            vec![
                ("prefix", t("dsh.")),
                ("after", after),
                ("limit", SdkValue::Int(2)),
            ],
        );
        assert!(names.len() <= 2, "{names:?}");
        paged.extend(names);
        if next == SdkValue::Null {
            break;
        }
        after = next;
    }
    assert_eq!(paged, ["dsh.a", "dsh.b", "dsh.c", "dsh.x.1"]);
    let (kept, _) = branch_page(
        &fixture,
        vec![("prefix", t("dsh.")), ("excludePrefix", t("dsh.x"))],
    );
    assert_eq!(kept, ["dsh.a", "dsh.b", "dsh.c"]);
    // an excluded prefix in the middle of the names is jumped over
    let (rest, _) = branch_page(&fixture, vec![("excludePrefix", t("dsh."))]);
    assert_eq!(rest, ["main", "other"]);
    // a page's rows are those each name alone answers, main's wherever its
    // place is: between others, last, or alone in the page
    for fields in [
        vec![],
        vec![("prefix", t("m"))],
        vec![("prefix", t("main"))],
        vec![("excludePrefix", t("o"))],
        vec![("after", t("dsh.b")), ("limit", SdkValue::Int(3))],
    ] {
        let page = fixture.call("branch.list", fields.clone());
        assert!(texts(&page, "branch").contains(&"main"), "{fields:?}");
        for row in items(&page) {
            let name = row.get_text("branch").unwrap();
            let alone = fixture.call("branch.list", vec![("name", t(name))]);
            assert_eq!(items(&alone), std::slice::from_ref(row), "{fields:?}");
        }
    }
    for limit in [0, 1001] {
        let refusal = refused(
            &fixture,
            "branch.list",
            vec![("limit", SdkValue::Int(limit))],
        );
        assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    }
    fixture.cleanup();
}

#[test]
fn a_commit_list_pages_from_the_commit_it_started_at() {
    let fixture = seeded("history-commit-pages");
    fixture.fork("feat");
    for n in 0..3 {
        fixture.apply("feat", vec![write(&format!("/f{n}.txt"), "x\n")]);
    }
    let page = |fields: Vec<(&str, SdkValue)>| {
        let mut fields = fields;
        fields.push(("branch", t("feat")));
        fixture.call("commit.list", fields)
    };
    let first = page(vec![("limit", SdkValue::Int(2))]);
    let ids: Vec<String> = texts(&first, "commit")
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], head(&fixture, "feat"));
    assert_eq!(first.get_text("next"), Some(ids[1].as_str()));
    let pin = first.get_text("at").unwrap().to_owned();
    assert_eq!(pin, ids[0]);
    assert!(ids.iter().all(|id| id.len() == 66), "{ids:?}");
    assert_eq!(texts(&first, "via"), ["file", "file"]);
    // the Branch moves on; the next page still lists the history pinned
    fixture.apply("feat", vec![write("/later.txt", "y\n")]);
    let second = page(vec![
        ("at", t(&pin)),
        ("after", t(&ids[1])),
        ("limit", SdkValue::Int(2)),
    ]);
    let later = texts(&second, "commit");
    assert!(!later.is_empty());
    assert!(
        !later.contains(&head(&fixture, "feat").as_str()),
        "{later:?}"
    );
    assert!(!later.iter().any(|id| ids.contains(&id.to_string())));
    assert_eq!(second.get_text("at"), Some(pin.as_str()));
    // `at` by a prefix starts the list at that Commit
    let from_second = page(vec![("at", t(&ids[1][..12])), ("limit", SdkValue::Int(1))]);
    assert_eq!(texts(&from_second, "commit"), [ids[1].as_str()]);
    // a pin no Commit has is NotFound's NoSuchCommit, not an empty page
    let gone = format!("{}{}", &pin[..2], "0".repeat(64));
    let refusal = refused(
        &fixture,
        "commit.list",
        vec![
            ("branch", t("feat")),
            ("at", t(&gone)),
            ("after", t(&ids[1])),
        ],
    );
    assert_eq!(refusal.code, "NoSuchCommit", "{refusal:?}");
    // another Branch's Commit is not in this one's history
    fixture.fork("other");
    fixture.apply("other", vec![write("/o.txt", "o\n")]);
    let refusal = refused(
        &fixture,
        "commit.list",
        vec![("branch", t("feat")), ("at", t(&head(&fixture, "other")))],
    );
    assert_eq!(refusal.code, "NotInHistory", "{refusal:?}");
    fixture.cleanup();
}

#[test]
fn a_commit_page_resumes_only_on_the_pinned_first_parent_chain() {
    let f = seeded("history-commit-resume");
    f.fork("feat");
    f.apply("feat", vec![write("/f", "one\n")]);
    let first = head(&f, "feat");
    f.apply("feat", vec![write("/f", "two\n")]);
    let pin = head(&f, "feat");
    f.fork("other");
    // Metadata-only changes let the fast-forward below reuse both Commits.
    let side = f.chmods("other", &[("/a.txt", 0o600)], 77);
    let other = f.chmods("other", &[("/dir/b.txt", 0o600)], 78);

    let reject = |at: Option<&str>, after: &str| {
        let mut fields = vec![("branch", t("feat")), ("after", t(after))];
        if let Some(at) = at {
            fields.push(("at", t(at)));
        }
        let refusal = refused(&f, "commit.list", fields);
        assert_eq!(refusal.code, "NotInHistory", "{refusal:?}");
    };
    reject(Some(&pin), &other);
    reject(None, &other);
    reject(Some(&other), &other);
    reject(Some(&first), &pin);
    reject(None, &head(&f, "main"));

    // The merge brings the other Branch into history as a second parent,
    // never as a row of the list starting at the merge.
    merge(&f, vec![("branch", t("feat")), ("with", t("other"))]).unwrap();
    let merged = head(&f, "feat");
    reject(Some(&merged), &other);
    reject(None, &other);
    let page = f.call(
        "commit.list",
        vec![("branch", t("feat")), ("at", t(&pin)), ("after", t(&pin))],
    );
    assert_eq!(texts(&page, "commit"), [first.as_str()]);

    // Explicitly starting at a merged Commit still lists its own parents.
    let page = f.call(
        "commit.list",
        vec![
            ("branch", t("feat")),
            ("at", t(&other)),
            ("after", t(&other)),
        ],
    );
    assert_eq!(texts(&page, "commit"), [side.as_str()]);

    // A fast-forward reuses the source's Commits, including their original
    // Branch names. They are valid positions on the destination's chain.
    f.fork("fast");
    let fast = merge(&f, vec![("branch", t("fast")), ("with", t("other"))]).unwrap();
    assert!(fast.get_bool("fastForward"), "{fast:?}");
    let page = f.call(
        "commit.list",
        vec![("branch", t("fast")), ("after", t(&other))],
    );
    assert_eq!(texts(&page, "branch"), ["other"]);
    assert_eq!(page.get("at"), Some(&SdkValue::Null));
    f.cleanup();
}

#[test]
fn a_commit_page_cannot_resume_at_or_before_the_fork() {
    let f = seeded("history-commit-fork");
    f.fork("base");
    f.apply("base", vec![write("/a", "one\n")]);
    let older = head(&f, "base");
    f.call(
        "branch.fork",
        vec![("name", t("side")), ("from", t("base"))],
    );
    f.apply("base", vec![write("/a", "two\n")]);
    let fork = head(&f, "base");
    f.call("branch.fork", vec![("name", t("tip")), ("from", t("base"))]);
    f.apply("base", vec![write("/a", "later\n")]);
    f.apply("tip", vec![write("/b", "three\n")]);
    let pin = head(&f, "tip");
    let page = f.call(
        "commit.list",
        vec![("branch", t("tip")), ("at", t(&pin)), ("after", t(&pin))],
    );
    assert!(items(&page).is_empty());
    assert_eq!(page.get_text("forkedFrom"), Some(fork.as_str()));
    let before = f.call("commit.list", vec![("branch", t("tip")), ("at", t(&older))]);
    assert!(items(&before).is_empty());
    f.apply("side", vec![write("/side", "x\n")]);
    let side = head(&f, "side");
    merge(&f, vec![("branch", t("tip")), ("with", t("side"))]).unwrap();
    let page = f.call("commit.list", vec![("branch", t("tip")), ("at", t(&side))]);
    assert_eq!(texts(&page, "commit"), [side.as_str()]);
    for (at, after) in [
        (&pin, &fork),
        (&pin, &older),
        (&older, &older),
        (&side, &older),
    ] {
        let refusal = refused(
            &f,
            "commit.list",
            vec![("branch", t("tip")), ("at", t(at)), ("after", t(after))],
        );
        assert_eq!(refusal.code, "NotInHistory", "{refusal:?}");
    }
    f.cleanup();
}

#[test]
fn a_commit_is_read_by_its_id_or_a_prefix_without_its_branch() {
    let fixture = seeded("history-commit-prefix");
    fixture.fork("feat");
    fixture.apply("feat", vec![write("/n.txt", "n\n")]);
    let id = head(&fixture, "feat");
    let get = |commit: &str| fixture.try_call("commit.get", vec![("commit", t(commit))]);
    for given in [id.as_str(), &id[..8], &id[..20]] {
        let commit = get(given).unwrap();
        assert_eq!(commit.get_text("commit"), Some(id.as_str()), "{given}");
        assert_eq!(commit.get_text("branch"), Some("feat"));
        assert_eq!(commit.get_text("via"), Some("file"));
    }
    // the same id and prefixes in uppercase hex read the same Commit, as
    // `commit.get --attempt` and the hex decoder already read them
    for given in [
        id.to_uppercase(),
        id[..8].to_uppercase(),
        id[..20].to_uppercase(),
    ] {
        let commit = get(&given).unwrap();
        assert_eq!(commit.get_text("commit"), Some(id.as_str()), "{given}");
    }
    // too short, not hex, or naming nothing
    for (given, code) in [
        (&id[..7], "InvalidInput"),
        ("zzzzzzzzzz", "InvalidInput"),
        (&format!("{}{}", &id[..2], "000000")[..], "NoSuchCommit"),
    ] {
        let refusal = get(given).unwrap_err();
        assert_eq!(refusal.code, code, "{given}: {refusal:?}");
    }
    // main's publication reads the same way, as a Layer
    let main = head(&fixture, "main");
    let layer = get(&main[..10]).unwrap();
    assert_eq!(layer.get_text("commit"), Some(main.as_str()));
    assert_eq!(layer.get_text("via"), Some("init"));
    // a named Branch must hold it
    let refusal = refused(
        &fixture,
        "commit.get",
        vec![("commit", t(&id)), ("branch", t("main"))],
    );
    assert_eq!(refusal.code, "NotInHistory", "{refusal:?}");
    fixture.cleanup();
}

fn diff(fixture: &Fixture, fields: Vec<(&str, SdkValue)>) -> SdkValue {
    fixture.call("commit.diff", fields)
}

#[test]
fn a_diff_compares_from_its_default_side_within_its_path() {
    let fixture = seeded("history-diff-sides");
    fixture.fork("feat");
    fixture.apply("feat", vec![write("/dir/new.txt", "new\n")]);
    let first = head(&fixture, "feat");
    fixture.apply("feat", vec![write("/a.txt", "two\n")]);
    let second = head(&fixture, "feat");
    let main = head(&fixture, "main");

    // a Branch: from its fork point
    let branch = diff(&fixture, vec![("ref", t("feat"))]);
    let paths = texts(&branch, "path");
    assert!(
        paths.contains(&"/a.txt") && paths.contains(&"/dir/new.txt"),
        "{paths:?}"
    );
    assert_eq!(branch.get_text("from"), Some(main.as_str()));
    assert_eq!(branch.get_text("to"), Some(second.as_str()));
    // within a path: that folder and what is under it
    let scoped = diff(&fixture, vec![("ref", t("feat")), ("path", t("/dir"))]);
    let paths = texts(&scoped, "path");
    assert!(paths.contains(&"/dir/new.txt"), "{paths:?}");
    assert!(paths.iter().all(|p| p.starts_with("/dir")), "{paths:?}");
    let file = diff(&fixture, vec![("ref", t("feat")), ("path", t("/a.txt"))]);
    assert_eq!(texts(&file, "path"), ["/a.txt"]);
    assert_eq!(texts(&file, "change"), ["modified"]);
    // a Commit: from its parent
    let commit = diff(&fixture, vec![("ref", t(&second[..12]))]);
    let paths = texts(&commit, "path");
    assert!(
        paths.contains(&"/a.txt") && !paths.contains(&"/dir/new.txt"),
        "{paths:?}"
    );
    assert_eq!(commit.get_text("from"), Some(first.as_str()));
    // a Branch's first Commit: from the base it was saved on
    let base = diff(&fixture, vec![("ref", t(&first))]);
    let paths = texts(&base, "path");
    assert!(
        paths.contains(&"/dir/new.txt") && !paths.contains(&"/a.txt"),
        "{paths:?}"
    );
    assert_eq!(base.get_text("from"), Some(main.as_str()));
    // main's first publication: from the empty tree, every path added
    let empty = diff(&fixture, vec![("ref", t("main"))]);
    assert_eq!(empty.get("from"), Some(&SdkValue::Null));
    assert_eq!(empty.get("fromRoot"), Some(&SdkValue::Null));
    let paths = texts(&empty, "path");
    assert!(
        paths.contains(&"/a.txt") && paths.contains(&"/dir/b.txt"),
        "{paths:?}"
    );
    assert!(texts(&empty, "change").iter().all(|c| *c == "added"));
    let empty_dir = diff(&fixture, vec![("ref", t("main")), ("path", t("/dir"))]);
    assert_eq!(texts(&empty_dir, "path"), ["/dir/b.txt"]);
    // an explicit `from`, a Branch name first
    let named = diff(&fixture, vec![("ref", t("feat")), ("from", t("main"))]);
    assert_eq!(texts(&named, "path"), texts(&branch, "path"));
    // lines only when asked
    let lines = diff(
        &fixture,
        vec![
            ("ref", t("feat")),
            ("path", t("/a.txt")),
            ("hunks", SdkValue::Bool(true)),
        ],
    );
    assert_ne!(items(&lines)[0].get("hunks"), Some(&SdkValue::Null));
    assert_eq!(items(&file)[0].get("hunks"), Some(&SdkValue::Null));
    fixture.cleanup();
}

#[test]
fn a_later_diff_page_compares_the_commits_the_first_page_pinned() {
    let fixture = seeded("history-diff-pins");
    fixture.fork("feat");
    fixture.apply(
        "feat",
        vec![write("/a.txt", "two\n"), write("/z.txt", "z\n")],
    );
    let first = diff(
        &fixture,
        vec![("ref", t("feat")), ("limit", SdkValue::Int(1))],
    );
    assert_eq!(items(&first).len(), 1);
    let next = first.get_text("next").expect("a next path").to_owned();
    let to = first.get_text("to").unwrap().to_owned();
    let from = first.get_text("from").unwrap().to_owned();
    // feat moves on; the pinned page does not see it
    fixture.apply("feat", vec![write("/b-late.txt", "late\n")]);
    let mut seen = texts(&first, "path")
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>();
    let mut after = next;
    for _ in 0..8 {
        let page = diff(
            &fixture,
            vec![
                ("pinned", SdkValue::Bool(true)),
                ("pinTo", t(&to)),
                ("pinFrom", t(&from)),
                ("after", t(&after)),
                ("limit", SdkValue::Int(1)),
            ],
        );
        seen.extend(texts(&page, "path").iter().map(|p| p.to_string()));
        match page.get_text("next") {
            Some(next) => after = next.to_owned(),
            None => break,
        }
    }
    assert!(seen.contains(&"/a.txt".to_owned()) && seen.contains(&"/z.txt".to_owned()));
    assert!(!seen.contains(&"/b-late.txt".to_owned()), "{seen:?}");
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, seen, "pages repeat or go back");
    fixture.cleanup();
}

fn merge(fixture: &Fixture, fields: Vec<(&str, SdkValue)>) -> Result<SdkValue, SdkRefusal> {
    fixture.try_call("branch.merge", fields)
}

#[test]
fn a_merge_moves_an_existing_branch_or_leaves_it_unchanged() {
    let fixture = seeded("history-merge-into");
    fixture.fork("left");
    fixture.fork("right");
    fixture.chmod("right", "/a.txt", 0o600);
    let right = head(&fixture, "right");
    let into_left = || vec![("branch", t("left")), ("with", t("right"))];
    // left has nothing of its own: a fast-forward to right's head
    let forward = merge(&fixture, into_left()).unwrap();
    assert!(forward.get_bool("fastForward"), "{forward:?}");
    assert!(!forward.get_bool("unchanged"));
    assert_eq!(head(&fixture, "left"), right);
    assert_eq!(forward.get_text("commit"), Some(right.as_str()));
    // again: left already holds right, nothing changes
    let again = merge(&fixture, into_left()).unwrap();
    assert!(again.get_bool("unchanged"), "{again:?}");
    assert_eq!(again.get_text("commit"), Some(right.as_str()));
    assert_eq!(head(&fixture, "left"), right);
    // both move: a merge Commit on left, if left is where the caller read it
    fixture.apply("left", vec![write("/l.txt", "l\n")]);
    fixture.apply("right", vec![write("/r2.txt", "r2\n")]);
    let left = head(&fixture, "left");
    let mut stale = into_left();
    stale.push(("expected", t(&right)));
    let refusal = merge(&fixture, stale).unwrap_err();
    assert_eq!(refusal.code, "HeadMoved", "{refusal:?}");
    assert_eq!(refusal.detail.get_text("head"), Some(left.as_str()));
    assert_eq!(head(&fixture, "left"), left);
    let mut expected = into_left();
    expected.push(("expected", t(&left[..10])));
    let merged = merge(&fixture, expected).unwrap();
    assert!(!merged.get_bool("fastForward") && !merged.get_bool("unchanged"));
    let commit = head(&fixture, "left");
    assert_eq!(merged.get_text("commit"), Some(commit.as_str()));
    let read = fixture.call("commit.get", vec![("commit", t(&commit))]);
    assert_eq!(read.get_text("via"), Some("merge"));
    assert_eq!(read.get_text("parent"), Some(left.as_str()));
    assert_eq!(
        read.get_text("secondParent"),
        Some(head(&fixture, "right").as_str())
    );
    // the old form: the result is a new Branch and left stays
    let mut into = into_left();
    into.push(("name", t("both")));
    merge(&fixture, into).unwrap();
    assert_eq!(head(&fixture, "left"), commit);
    // main moves only by publishing
    let refusal = merge(&fixture, vec![("branch", t("main")), ("with", t("left"))]).unwrap_err();
    assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    fixture.cleanup();
}

#[test]
fn a_publish_names_the_commit_it_publishes() {
    let fixture = seeded("history-publish-at");
    fixture.fork("feat");
    fixture.apply("feat", vec![write("/one.txt", "1\n")]);
    let one = head(&fixture, "feat");
    fixture.apply("feat", vec![write("/two.txt", "2\n")]);
    let main = head(&fixture, "main");
    let publish = |fields: Vec<(&str, SdkValue)>| {
        let mut fields = fields;
        fields.push(("branch", t("feat")));
        fixture.try_call("branch.publish", fields)
    };
    // main's Layer is in feat's history but is no Commit to publish
    let refusal = publish(vec![("at", t(&main))]).unwrap_err();
    assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    // another Branch's Commit is not in feat's history
    fixture.fork("other");
    fixture.apply("other", vec![write("/o.txt", "o\n")]);
    let refusal = publish(vec![("at", t(&head(&fixture, "other")))]).unwrap_err();
    assert_eq!(refusal.code, "NotInHistory", "{refusal:?}");
    // `expected` names main's head; a Branch's Commit is not one
    let refusal = publish(vec![("expected", t(&one))]).unwrap_err();
    assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    let published = publish(vec![("at", t(&one[..12])), ("expected", t(&main[..12]))]).unwrap();
    let layer = published.get("publishedLayer").unwrap();
    assert_eq!(layer.get_text("sourceCommit"), Some(one.as_str()));
    assert_eq!(published.get_text("basedOn"), Some(main.as_str()));
    assert_eq!(head(&fixture, "main"), layer.get_text("id").unwrap());
    // the expected head is now stale: refused, naming main's head
    let refusal = publish(vec![("expected", t(&main))]).unwrap_err();
    assert_eq!(
        refusal.detail.get_text("head"),
        Some(head(&fixture, "main").as_str()),
        "{refusal:?}"
    );
    fixture.cleanup();
}

/// A publication of main records no message of its own: `commit.get` and
/// `commit.list` answer the message of the Commit it published, the one
/// `at` names included, and no caller.
#[test]
fn a_publication_answers_the_message_of_the_commit_it_published() {
    let fixture = seeded("history-publication-message");
    fixture.fork("feat");
    let say = |path: &str, message: &str| {
        fixture.call(
            "file.apply",
            vec![
                ("branch", t("feat")),
                ("changes", SdkValue::List(vec![write(path, "x\n")])),
                ("message", t(message)),
                ("caller", t("agent-a")),
            ],
        );
    };
    say("/one.txt", "corpus: 12 files");
    let one = head(&fixture, "feat");
    say("/two.txt", "corpus: 13 files");
    let publish = |fields: Vec<(&str, SdkValue)>| {
        let mut fields = fields;
        fields.push(("branch", t("feat")));
        let published = fixture.call("branch.publish", fields);
        let layer = published.get("publishedLayer").unwrap();
        layer.get_text("id").unwrap().to_owned()
    };
    let older = publish(vec![("at", t(&one))]);
    let read = fixture.call("commit.get", vec![("commit", t(&older))]);
    assert_eq!(read.get_text("message"), Some("corpus: 12 files"));
    assert_eq!(read.get_text("via"), Some("publish"));
    assert_eq!(read.get("caller"), Some(&SdkValue::Null));
    let newer = publish(vec![]);
    for after in [&newer, &one] {
        let invalid = refused(
            &fixture,
            "commit.list",
            vec![
                ("branch", t("main")),
                ("at", t(&older)),
                ("after", t(after)),
            ],
        );
        assert_eq!(invalid.code, "NotInHistory", "{invalid:?}");
    }
    let read = fixture.call("commit.get", vec![("commit", t(&newer))]);
    assert_eq!(read.get_text("message"), Some("corpus: 13 files"));
    // main's list: both publications, then the project's first Layer,
    // which published no Commit
    let listed = fixture.call("commit.list", vec![("branch", t("main"))]);
    assert_eq!(
        texts(&listed, "message"),
        ["corpus: 13 files", "corpus: 12 files", "<none>"]
    );
    fixture.cleanup();
}

/// `branch.fork` with a named `from` Branch and `at` Commit resolves through that live
/// Branch and accepts any Commit in its DAG history: an ancestor whose creating
/// Branch was removed, a Commit that entered via merge (`second_parent`), and a
/// Commit absorbed into a published Layer on a Branch with `head_commit == None`.
#[test]
fn a_fork_at_a_commit_follows_the_named_branch_history() {
    let fixture = seeded("history-fork-at-ancestry");
    let fork_at = |name: &str, from: &str, at: &str| {
        fixture.try_call(
            "branch.fork",
            vec![("name", t(name)), ("from", t(from)), ("at", t(at))],
        )
    };
    let read_text = |branch: &str, path: &str| {
        fixture
            .call("file.read", vec![("branch", t(branch)), ("path", t(path))])
            .get_text("text")
            .unwrap()
            .to_owned()
    };

    // 1. Inherited Commit whose creating Branch (`a`) is removed while live
    //    Branch `b` moved past it.
    fixture.fork("a");
    fixture.apply("a", vec![write("/from_a.txt", "a1\n")]);
    let c1 = head(&fixture, "a");
    fixture.call("branch.fork", vec![("name", t("b")), ("from", t("a"))]);
    fixture.apply("b", vec![write("/from_b.txt", "b1\n")]);
    fixture.call("branch.remove", vec![("branch", t("a"))]);

    let forked = fork_at("from-removed", "b", &c1).unwrap();
    assert_eq!(forked.get_text("commit"), Some(c1.as_str()));
    assert_eq!(read_text("from-removed", "/from_a.txt"), "a1\n");
    let missing = refused(
        &fixture,
        "file.read",
        vec![("branch", t("from-removed")), ("path", t("/from_b.txt"))],
    );
    assert_eq!(missing.code, "NoSuchPath", "{missing:?}");

    // 2. Commit that entered `b` via merge (`second_parent`), both when its
    //    creating Branch is removed and when its creating Branch moved ahead.
    fixture.fork("side");
    fixture.apply("side", vec![write("/side.txt", "s1\n")]);
    let c_side = head(&fixture, "side");
    merge(&fixture, vec![("branch", t("b")), ("with", t("side"))]).unwrap();
    fixture.call("branch.remove", vec![("branch", t("side"))]);

    let forked_merged = fork_at("from-merged", "b", &c_side).unwrap();
    assert_eq!(forked_merged.get_text("commit"), Some(c_side.as_str()));
    assert_eq!(read_text("from-merged", "/side.txt"), "s1\n");
    let missing = refused(
        &fixture,
        "file.read",
        vec![("branch", t("from-merged")), ("path", t("/from_b.txt"))],
    );
    assert_eq!(missing.code, "NoSuchPath", "{missing:?}");

    fixture.fork("side2");
    fixture.apply("side2", vec![write("/side2.txt", "s2\n")]);
    let c_side2 = head(&fixture, "side2");
    merge(&fixture, vec![("branch", t("b")), ("with", t("side2"))]).unwrap();
    fixture.apply("side2", vec![write("/side2-later.txt", "later\n")]);

    let forked_merged_live = fork_at("from-merged-live", "b", &c_side2).unwrap();
    assert_eq!(
        forked_merged_live.get_text("commit"),
        Some(c_side2.as_str())
    );
    assert_eq!(read_text("from-merged-live", "/side2.txt"), "s2\n");

    // 3. Commit published into a main Layer, creating Branch removed, child
    //    forked from main (`head_commit == None`).
    fixture.fork("pubsrc");
    fixture.apply("pubsrc", vec![write("/pub.txt", "p1\n")]);
    let c_pub = head(&fixture, "pubsrc");
    fixture.call("branch.publish", vec![("branch", t("pubsrc"))]);
    fixture.call("branch.remove", vec![("branch", t("pubsrc"))]);
    fixture.fork("pubchild");
    let inherited = fixture.call(
        "commit.list",
        vec![("branch", t("pubchild")), ("at", t(&c_pub))],
    );
    assert!(items(&inherited).is_empty(), "{inherited:?}");
    let invalid = refused(
        &fixture,
        "commit.list",
        vec![
            ("branch", t("pubchild")),
            ("at", t(&c_pub)),
            ("after", t(&c_pub)),
        ],
    );
    assert_eq!(invalid.code, "NotInHistory");

    let forked_pub = fork_at("from-published", "pubchild", &c_pub).unwrap();
    assert_eq!(forked_pub.get_text("commit"), Some(c_pub.as_str()));
    assert_eq!(read_text("from-published", "/pub.txt"), "p1\n");

    // Guards: an unrelated Commit, a Commit on main, and a removed source
    // Branch remain refused.
    fixture.fork("unrelated");
    fixture.apply("unrelated", vec![write("/u.txt", "u\n")]);
    let c_unrelated = head(&fixture, "unrelated");
    assert_eq!(
        fork_at("bad-unrelated", "b", &c_unrelated)
            .unwrap_err()
            .code,
        "NotInHistory"
    );
    assert_eq!(
        fork_at("bad-main-commit", "main", &c_pub).unwrap_err().code,
        "NotInHistory"
    );
    assert_eq!(
        fork_at("bad-removed-source", "a", &c1).unwrap_err().code,
        "NoSuchBranch"
    );
    fixture.cleanup();
}

#[test]
fn a_page_checks_branch_limit_pin_and_after_in_order() {
    let f = seeded("page-refusals");
    f.fork("one");
    f.fork("two");
    f.apply("one", vec![write("/first", "first")]);
    let first = head(&f, "one");
    f.apply("one", vec![write("/second", "second")]);
    let pin = head(&f, "one");
    let page = f.call(
        "commit.list",
        vec![
            ("branch", t("one")),
            ("at", t(&pin[..12])),
            ("after", t(&pin[..12])),
        ],
    );
    assert_eq!(texts(&page, "commit"), [&first]);
    let missing = format!("12{}", "00".repeat(32));
    for (branch, limit, at, expected) in [
        ("absent", 0, "bad", "NoSuchBranch"),
        ("one", 0, &missing, "InvalidInput"),
        ("one", 1, &missing, "NoSuchCommit"),
        ("two", 1, &pin, "NotInHistory"),
        ("one", 1, &pin, "InvalidInput"),
    ] {
        let err = refused(
            &f,
            "commit.list",
            vec![
                ("branch", t(branch)),
                ("limit", SdkValue::Int(limit)),
                ("at", t(at)),
                ("after", t("bad")),
            ],
        );
        assert_eq!(err.code, expected, "{err:?}");
    }
    f.cleanup();
}

fn check_commit_pages(f: &Fixture, branch: &str, at: Option<&str>, expected: &[&str]) {
    for limits in [[100_usize; 3], [1, 3, 2]] {
        let mut offset = 0;
        for limit in limits.into_iter().cycle() {
            let mut fields = vec![
                ("branch", t(branch)),
                ("limit", SdkValue::Int(limit as i64)),
            ];
            if let Some(pin) = at {
                fields.push(("at", t(pin)));
            }
            if offset > 0 {
                fields.push(("after", t(expected[offset - 1])));
            }
            let page = f.call("commit.list", fields);
            let end = (offset + limit).min(expected.len());
            let next = (end < expected.len()).then(|| expected[end - 1]);
            assert_eq!(
                texts(&page, "commit"),
                &expected[offset..end],
                "{branch} at {at:?} offset {offset} limit {limit}"
            );
            assert_eq!(page.get_text("next"), next, "{page:?}");
            if next.is_none() {
                break;
            }
            offset = end;
        }
    }
}

#[test]
fn a_fast_forward_to_a_publication_keeps_an_empty_list_unpinned() {
    let f = seeded("history-commit-empty");
    f.fork("empty");
    f.fork("source");
    f.chmods("source", &[("/a.txt", 0o600)], 77);
    f.call("branch.publish", vec![("branch", t("source"))]);
    let updated = merge(&f, vec![("branch", t("empty")), ("with", t("main"))]).unwrap();
    assert!(updated.get_bool("fastForward"), "{updated:?}");
    let empty = f.call("commit.list", vec![("branch", t("empty"))]);
    assert!(items(&empty).is_empty());
    assert_eq!(empty.get("at"), Some(&SdkValue::Null));
    f.cleanup();
}

#[test]
fn commit_pages_match_a_seeded_dag_at_every_reachable_commit() {
    use crate::ancestry_oracle::Lcg;
    use std::collections::HashMap;

    let f = seeded("history-commit-dag");
    let mut rng = Lcg(1840);
    let initial = head(&f, "main");
    for branch in ["source", "fast", "replacement"] {
        f.fork(branch);
    }
    let one = f.chmods("source", &[("/a.txt", 0o600)], 77);
    let two = f.chmods("source", &[("/dir/b.txt", 0o600)], 78);
    let fast = merge(&f, vec![("branch", t("fast")), ("with", t("source"))]).unwrap();
    assert!(fast.get_bool("fastForward"), "{fast:?}");
    check_commit_pages(&f, "fast", None, &[&two, &one]);

    // Record only first-parent edges created after tip's fork. All older
    // nodes are inherited, even on sides that never pass through the fork.
    f.apply("fast", vec![write("/base", "base\n")]);
    f.call("branch.fork", vec![("name", t("tip")), ("from", t("fast"))]);
    let mut tip = head(&f, "fast");
    let mut pins = vec![one, two, tip.clone()];
    let mut parents = HashMap::new();
    for round in 0..5 {
        // A side can start at an inherited Commit, a merge or a past side.
        let name = format!("side{round}");
        let mut side = pins[rng.below(pins.len())].clone();
        f.call(
            "branch.fork",
            vec![("name", t(&name)), ("from", t("tip")), ("at", t(&side))],
        );
        for i in 0..=rng.below(3) {
            f.apply(&name, vec![write(&format!("/{name}-{i}"), "side\n")]);
            let new = head(&f, &name);
            parents.insert(new.clone(), side);
            side = new;
            pins.push(side.clone());
        }
        f.apply("tip", vec![write(&format!("/tip-{round}"), "tip\n")]);
        let left = head(&f, "tip");
        parents.insert(left.clone(), tip);
        pins.push(left.clone());
        let merged = merge(&f, vec![("branch", t("tip")), ("with", t(&name))]).unwrap();
        assert!(!merged.get_bool("fastForward") && !merged.get_bool("unchanged"));
        tip = merged.get_text("commit").unwrap().to_owned();
        parents.insert(tip.clone(), left);
        pins.push(tip.clone());

        // A second parent is a valid pin, never a continuation of the merge.
        let bad = refused(
            &f,
            "commit.list",
            vec![("branch", t("tip")), ("at", t(&tip)), ("after", t(&side))],
        );
        assert_eq!(bad.code, "NotInHistory", "{bad:?}");
    }
    for pin in &pins {
        let mut expected = Vec::new();
        let mut node = pin;
        while let Some(parent) = parents.get(node) {
            expected.push(node.as_str());
            node = parent;
        }
        check_commit_pages(&f, "tip", Some(pin), &expected);
        if pin == &tip {
            check_commit_pages(&f, "tip", None, &expected);
        }
    }

    // A forced overwrite changes the tree, but both publications' source
    // histories are inherited by the next Branch forked from main.
    f.call("branch.publish", vec![("branch", t("tip"))]);
    let published = head(&f, "main");
    f.apply("replacement", vec![write("/replace", "replacement\n")]);
    let replacement = head(&f, "replacement");
    let stale = refused(&f, "branch.publish", vec![("branch", t("replacement"))]);
    assert_eq!(stale.code, "HeadMoved", "{stale:?}");
    f.call(
        "branch.publish",
        vec![
            ("branch", t("replacement")),
            ("force", SdkValue::Bool(true)),
        ],
    );
    let latest = head(&f, "main");
    check_commit_pages(&f, "main", None, &[&latest, &published, &initial]);
    check_commit_pages(&f, "main", Some(&published), &[&published, &initial]);
    f.fork("child");
    pins.push(replacement);
    for pin in &pins {
        check_commit_pages(&f, "child", Some(pin), &[]);
    }
    f.cleanup();
}
