//! The plan of a file call (#818 W6) also brings the lengths and the texts
//! of the files its changes come to, and on a Store that pays a round trip
//! per demand a streamed call takes its next changes together, so that they
//! are planned as a listed call's are. Neither changes an answer: the same
//! changes, listed and streamed, give the same reply or the same refusal at
//! the same change and leave the same tree, and an input lost after some
//! changes commits nothing and is refused as such, unless a change before
//! it is refused. Runs on SQLite, which plans nothing, and on PostgreSQL
//! with `LAYERFS_TEST_POSTGRES_URL` (NOT_RUN without it). There twelve
//! edits in as many directories cost no more round trips than four.
use crate::rt;
use crate::streamed::{lost, Item, Script};

use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use layerfs_store_service::{families, SDK_CACHE_BYTES};
use rt::{path_arg as path, t, Opened, Store};

type Answer = Result<SdkValue, SdkRefusal>;

/// One change with its text fields.
fn change(op: &str, fields: &[(&str, &str)]) -> SdkValue {
    let fields = fields.iter().map(|(name, value)| (*name, t(value)));
    let all = std::iter::once(("op", t(op))).chain(fields);
    SdkValue::Map(all.map(|(name, value)| (name.to_owned(), value)).collect())
}

fn write(to: &str, content: &str) -> SdkValue {
    change("write", &[("path", to), ("content", content)])
}

fn edit(at: &str, old: &str, new: &str) -> SdkValue {
    change("edit", &[("path", at), ("oldText", old), ("newText", new)])
}

fn call(branch: &str, fields: Vec<(&str, SdkValue)>) -> SdkCall {
    let mut all = vec![
        ("project", t(rt::PROJECT)),
        ("branch", t(branch)),
        ("showChanges", SdkValue::Bool(true)),
    ];
    all.extend(fields);
    SdkCall {
        method: "file.apply".into(),
        args: SdkValue::Map(
            all.into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        ),
    }
}

fn listed(opened: &Opened, branch: &str, changes: &[SdkValue]) -> Answer {
    let changes = SdkValue::List(changes.to_vec());
    families::call(&opened.service, &call(branch, vec![("changes", changes)]))
}

/// `changes` as a stream gives them: a write's content follows it in pieces.
fn items(changes: &[SdkValue]) -> Vec<Item> {
    let mut items = Vec::new();
    for change in changes {
        let content = change.get_text("content").map(str::to_owned);
        let (Some(content), SdkValue::Map(fields)) = (content, change) else {
            items.push(Item::Change(change.clone()));
            continue;
        };
        let mut fields = fields.clone();
        fields.retain(|(name, _)| name != "content");
        fields.push(("streamed".to_owned(), SdkValue::Bool(true)));
        items.push(Item::Change(SdkValue::Map(fields)));
        let pieces = content.as_bytes().chunks(70_000);
        items.extend(pieces.map(|piece| Item::Piece(piece.to_vec())));
        items.push(Item::EndContent);
    }
    items
}

fn streamed(opened: &Opened, branch: &str, items: Vec<Item>) -> Answer {
    let mut source = Script::new(items);
    families::call_streamed(&opened.service, &call(branch, vec![]), &mut source)
}

/// What of an answer does not name its own Commit.
fn told(answer: &Answer) -> String {
    match answer {
        Ok(value) => format!(
            "{:?} replaced {:?} preview {:?}",
            value.get_text("kind"),
            value.get_int("replaced"),
            value.get("preview")
        ),
        Err(refusal) => format!("{} {} {:?}", refusal.code, refusal.message, refusal.detail),
    }
}

/// The tests' lists of changes, each on the tree the ones before it left.
fn cases() -> Vec<(&'static str, Vec<SdkValue>)> {
    let big = |byte: &str| byte.repeat(300_000) + "\n";
    let patch = |action: &str, at: &str, body: &str| {
        change(
            "patch",
            &[("path", at), ("action", action), ("patch", body)],
        )
    };
    vec![
        (
            "edits in ten directories",
            (0..10)
                .map(|d| edit(&format!("/src/d{d:02}/f001.txt"), "file ", "FILE "))
                .collect(),
        ),
        (
            "every kind of change",
            vec![
                edit("/src/d00/f002.txt", "file 0 2", "one\ntwo"),
                write("/src/d01/f002.txt", "file 1 2\n"),
                write("/src/d02/f002.txt", "file"),
                write("/src/d03/f002.txt", "file 3 2\nand a longer rest\n"),
                write("/new/a/b.txt", "made\n"),
                patch(
                    "modify",
                    "/src/d04/f002.txt",
                    "@@ -1 +1 @@\n-file 4 2\n+4\n",
                ),
                patch("delete", "/src/d04/f003.txt", "@@ -1 +0,0 @@\n-file 4 3\n"),
                patch("add", "/src/d04/new.txt", "@@ -0,0 +1 @@\n+added\n"),
                change("cp", &[("from", "/src/d05/f002.txt"), ("to", "/new/c.txt")]),
                change("mv", &[("from", "/src/d05/f003.txt"), ("to", "/new/d.txt")]),
                change("rm", &[("path", "/src/d06/f002.txt")]),
                change("mkdir", &[("path", "/new/e")]),
                edit("/text/big.txt", "needle here", "found"),
            ],
        ),
        (
            "changes of what a change before them made",
            vec![
                change("rm", &[("path", "/src/d07/f001.txt")]),
                write("/src/d07/f001.txt", "again\n"),
                edit("/src/d07/f001.txt", "again", "and again"),
                change("mv", &[("from", "/src/d08"), ("to", "/moved")]),
                edit("/moved/f004.txt", "file 8 4", "file eight"),
                write("/src/d08/f004.txt", "new here\n"),
                edit("/src/d08/f004.txt", "new", "newer"),
                edit("/src/d09/f004.txt", "file 9 4", "a"),
                edit("/src/d09/f004.txt", "a", "b"),
            ],
        ),
        (
            "contents past what is taken together",
            (0..6)
                .flat_map(|n| {
                    let at = format!("/big/{n}.txt");
                    let grow = edit(&format!("/src/d{n:02}/f010.txt"), "file ", "file: ");
                    [write(&at, &big("ab")), grow, edit(&at, "b\n", "c\n")]
                })
                .collect(),
        ),
        (
            "the same contents again, one changed at its end",
            (0..6)
                .map(|n| write(&format!("/big/{n}.txt"), &(big("ab") + &"x".repeat(n / 5))))
                .collect(),
        ),
        (
            "more changes than are taken together",
            (0..300)
                .map(|n| match n % 3 {
                    0 => write(&format!("/many/{}/{n}.txt", n % 7), &format!("{n}\n")),
                    1 => edit(&format!("/src/d00/f{:03}.txt", n % 100), "", "none"),
                    _ => edit(&format!("/src/d01/f{:03}.txt", n / 3), "file", "f"),
                })
                .filter(|change| change.get_text("oldText") != Some(""))
                .collect(),
        ),
        (
            "an edit refused between others",
            vec![
                write("/src/d00/ok.txt", "ok\n"),
                edit("/src/d01/f020.txt", "file ", "F "),
                edit("/src/d02/f020.txt", "not there", "x"),
                edit("/src/d03/absent.txt", "x", "y"),
            ],
        ),
        (
            "a change refused before it reads, after others",
            vec![
                edit("/src/d01/f021.txt", "file ", "F "),
                edit("/src/d02/f021.txt", "", "x"),
                edit("/src/d02/f022.txt", "file ", "x"),
            ],
        ),
        (
            "a missing file",
            vec![edit("/src/d01/ghost.txt", "a", "b"), write("/x", "x\n")],
        ),
    ]
}

fn scenario(store: &mut Store) {
    rt::probe_store(store);
    let opened = store.open("planned-files");
    for name in ["listed", "streamed"] {
        let fork = opened.call("branch.fork", vec![("name", t(name))]);
        fork.unwrap();
    }
    // The two trees differ in the times of what each call wrote, and in the
    // identities of what each made.
    let difference = || {
        let sides = vec![("ref", t("listed")), ("from", t("streamed"))];
        let answer = opened.call("commit.diff", sides).unwrap();
        let Some(SdkValue::List(mut items)) = answer.get("items").cloned() else {
            panic!("no items: {answer:?}");
        };
        items.retain(|item| {
            let own = matches!(item.get_text("change"), Some("mtime" | "identity"));
            let times = item.get("metadataFields") == Some(&SdkValue::List(vec![t("mtime")]));
            let same = item.get("content") == Some(&SdkValue::Bool(false));
            !(own && times && same)
        });
        items
    };
    for (case, changes) in cases() {
        let one = listed(&opened, "listed", &changes);
        let other = streamed(&opened, "streamed", items(&changes));
        assert_eq!(told(&other), told(&one), "{case}");
        assert_eq!(difference(), [], "{case}");
    }

    // The input is lost after three changes: refused as lost, unless one of
    // them is refused; nothing is committed either way.
    let head = |name| {
        let one = vec![("branch", t(name)), ("limit", SdkValue::Int(1))];
        format!("{:?}", opened.call("commit.list", one).unwrap())
    };
    let before = head("streamed");
    let mut whole = items(&[
        write("/src/d00/n.txt", "n\n"),
        edit("/src/d01/f030.txt", "file ", "F "),
        edit("/src/d02/f030.txt", "file ", "F "),
    ]);
    whole.push(Item::Lost);
    let answer = streamed(&opened, "streamed", whole).unwrap_err();
    assert_eq!((answer.code, answer.message), (lost().code, lost().message));
    let mut refused = items(&[
        edit("/src/d01/f030.txt", "file ", "F "),
        edit("/src/d02/f030.txt", "not there", "F "),
    ]);
    refused.push(Item::Lost);
    let answer = streamed(&opened, "streamed", refused).unwrap_err();
    assert_eq!(answer.code, "NoMatch");
    assert_eq!(answer.detail.get_int("index"), Some(1));
    let mut inside = items(&[write("/src/d00/n.txt", "n\n")]);
    inside.pop();
    inside.push(Item::Lost);
    let answer = streamed(&opened, "streamed", inside).unwrap_err();
    assert_eq!((answer.code, answer.message), (lost().code, lost().message));
    assert_eq!(head("streamed"), before, "nothing was committed");
    let absent = opened.call(
        "file.stat",
        vec![("branch", t("streamed")), path("/src/d00/n.txt")],
    );
    assert!(absent.is_err(), "{absent:?}");
    opened.stop();
}

#[test]
fn sqlite_streamed_changes_answer_as_listed_ones() {
    let mut store = Store::sqlite("planned-files-sqlite");
    scenario(&mut store);
}

#[test]
fn postgresql_streamed_changes_answer_as_listed_ones() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("plannedfiles") else {
        return;
    };
    scenario(&mut store);
}

/// Trips of the call's own Workspace reader and of its writer, each on a new
/// Store open with the SDK's cache: a smaller one gives up a planned length
/// before its change comes, and what that costs depends on its size.
#[test]
fn postgresql_edits_in_twelve_directories_cost_the_trips_of_four() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("planneddirs") else {
        return;
    };
    rt::probe_store(&mut store);
    let setup = store.open("fork");
    let mut trips = Vec::new();
    for n in [4, 12] {
        for stream in [false, true] {
            let name = format!("dirs-{n}-{stream}");
            let fork = setup.call("branch.fork", vec![("name", t(&name))]);
            fork.unwrap();
            let mut changes: Vec<SdkValue> = (0..n - 2)
                .map(|d| edit(&format!("/src/d{d:02}/f040.txt"), "file ", "F "))
                .collect();
            changes.push(edit("/deep/a/b/c/d/e/leaf.txt", "leaf", "LEAF"));
            changes.push(edit("/hist/other.txt", "o0", "o1"));
            let opened = store.open_sized(&name, SDK_CACHE_BYTES);
            let before = opened.work();
            let answer = match stream {
                true => streamed(&opened, &name, items(&changes)),
                false => listed(&opened, &name, &changes),
            };
            assert_eq!(told(&answer).split(' ').next(), Some("Some(\"Committed\")"));
            let work = rt::since(&opened.work(), &before);
            trips.push((n, stream, work[0].round_trips, work[2].round_trips));
            opened.stop();
        }
    }
    setup.stop();
    println!("PLANNED_FILES_TRIPS (changes, streamed, writer, reader) {trips:?}");
    let reader = |at: usize| trips[at].3;
    assert_eq!(reader(0), reader(1), "streamed as listed: {trips:?}");
    assert_eq!(reader(2), reader(3), "streamed as listed: {trips:?}");
    assert_eq!(
        [reader(0), reader(2)],
        [18, 16],
        "twelve as four: {trips:?}"
    );
}

/// Unified sections describe one before/after pair per file. A list of
/// explicit operations still describes a sequence, even across aliases.
fn patch_links(store: &mut Store) {
    use layerfs_store_service::filesystem::change::patch;
    let source = store.dir.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("a"), "old\n").unwrap();
    std::fs::hard_link(source.join("a"), source.join("z")).unwrap();
    std::fs::write(source.join("b"), "old\n").unwrap();
    std::fs::write(source.join("x"), "old\n").unwrap();
    for name in ["y", "extra"] {
        std::fs::hard_link(source.join("x"), source.join(name)).unwrap();
    }
    std::fs::write(source.join("m"), "one\ntwo\nthree\nlast").unwrap();
    std::fs::hard_link(source.join("m"), source.join("n")).unwrap();
    store.init(&source, &mut |_, _| {});
    let opened = store.open_sdk("patch-links");
    let fork = |name: &str| {
        opened.call("branch.fork", vec![("name", t(name))]).unwrap();
    };
    let read = |name: &str, at: &str| {
        opened
            .call("file.read", vec![("branch", t(name)), path(at)])
            .unwrap()
            .get_text("text")
            .unwrap()
            .to_owned()
    };
    let apply = |name: &str, diff: &str, stream: bool| {
        let SdkValue::List(changes) = patch::changes(diff).unwrap() else {
            unreachable!()
        };
        let mut fields = vec![("unifiedPatch", SdkValue::Bool(true))];
        if stream {
            families::call_streamed(
                &opened.service,
                &call(name, fields),
                &mut Script::new(items(&changes)),
            )
        } else {
            fields.push(("changes", SdkValue::List(changes)));
            families::call(&opened.service, &call(name, fields))
        }
    };
    let section = |name: &str, body: &str| format!("--- /{name}\n+++ /{name}\n{body}");
    let append = "@@ -1 +1,2 @@\n old\n+new\n";
    let replace = "@@ -1 +1 @@\n-old\n+new\n";
    let both = section("a", append) + &section("b", append);
    for (name, stream) in [("listed", false), ("streamed", true)] {
        fork(name);
        let before = opened.work();
        let result = apply(name, &(both.clone() + &section("z", append)), stream);
        let work = rt::since(&opened.work(), &before);
        println!("PATCH_LINKS {name} {}", rt::roles_json(&work));
        result.unwrap();
        for at in ["/a", "/b", "/z"] {
            assert_eq!(read(name, at), "old\nnew\n");
        }
    }
    // A replacement would no longer match the already updated text.
    fork("replace");
    apply(
        "replace",
        &(section("z", replace) + &section("a", replace)),
        false,
    )
    .unwrap();
    assert_eq!(read("replace", "/a"), "new\n");
    // A different amount of context can describe the same output.
    fork("context");
    apply(
        "context",
        &(section("a", append) + &section("z", "@@ -1,0 +2 @@\n+new\n")),
        true,
    )
    .unwrap();
    assert_eq!(read("context", "/z"), "old\nnew\n");
    // Non-identical hunks can move line numbers and change the final
    // newline. Validate the second name against the recovered original.
    fork("hunks");
    let split =
        "@@ -1 +1,2 @@\n one\n+insert\n@@ -4 +5 @@\n-last\n\\ No newline at end of file\n+end\n";
    let whole =
        "@@ -1,4 +1,5 @@\n one\n+insert\n two\n three\n-last\n\\ No newline at end of file\n+end\n";
    apply(
        "hunks",
        &(section("m", split) + &section("n", whole)),
        false,
    )
    .unwrap();
    assert_eq!(read("hunks", "/n"), "one\ninsert\ntwo\nthree\nend\n");
    fork("empty");
    let clear = "@@ -1 +0,0 @@\n-old\n";
    apply(
        "empty",
        &(section("a", clear) + &section("z", "@@ -1 +0,0 @@ clear\n-old\n")),
        false,
    )
    .unwrap();
    assert_eq!(read("empty", "/z"), "");
    fork("sequence");
    let combined = "@@ -1 +1,3 @@\n old\n+new\n+new\n";
    apply(
        "sequence",
        &(section("a", append).repeat(2) + &section("z", combined)),
        false,
    )
    .unwrap();
    assert_eq!(read("sequence", "/z"), "old\nnew\nnew\n");
    fork("refused");
    let head = || {
        opened
            .call("commit.list", vec![("branch", t("refused"))])
            .unwrap()
    };
    let initial = head();
    for other in [
        "@@ -1 +1,2 @@\n old\n+other\n",
        "@@ -2 +2 @@\n-new\n+other\n",
    ] {
        let refusal = apply("refused", &(both.clone() + &section("z", other)), false).unwrap_err();
        assert_eq!(refusal.code, "Conflict");
        assert_eq!(refusal.detail.get_int("index"), Some(2));
        assert_eq!(refusal.detail.get_text("op"), Some("patch"));
        assert_eq!(refusal.detail.get_text("path"), Some("/z"));
        assert_eq!(head(), initial);
        assert_eq!(read("refused", "/b"), "old\n");
        assert_eq!(read("refused", "/a"), "old\n");
    }
    // Removing a name is distinct from modifying its shared contents.
    fork("remove");
    let delete = "--- /z\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n";
    apply("remove", &(section("a", append) + delete), false).unwrap();
    assert_eq!(read("remove", "/a"), "old\nnew\n");
    assert!(opened
        .call("file.read", vec![("branch", t("remove")), path("/z")])
        .is_err());

    // Removing a different name must not disrupt edits to the same path,
    // regardless of whether another, unmentioned hard link still exists.
    fork("unlink");
    for (file, alias) in [("a", "z"), ("x", "y")] {
        let edit = section(file, append);
        let patch = edit.clone() + &delete.replace("/z", &format!("/{alias}")) + &edit;
        apply("unlink", &patch, false).unwrap();
        assert_eq!(read("unlink", &format!("/{file}")), "old\nnew\nnew\n");
    }

    fork("shared");
    let append_both = section("a", append) + &section("z", append);
    apply(
        "shared",
        &(append_both + delete + &section("a", append)),
        true,
    )
    .unwrap();
    assert_eq!(read("shared", "/a"), "old\nnew\n");
    fork("remove_after_sequence");
    let repeated = section("a", append).repeat(2);
    apply("remove_after_sequence", &(repeated + delete), false).unwrap();
    assert_eq!(read("remove_after_sequence", "/a"), "old\nnew\nnew\n");
    let invalid_delete = delete.replace("-old", "-wrong");
    let refusal = apply("refused", &(both + &invalid_delete), false).unwrap_err();
    assert_eq!(refusal.code, "Conflict");
    assert_eq!(refusal.detail.get_int("index"), Some(2));
    assert_eq!(head(), initial);
    fork("repeated");
    let twice = section("a", append).repeat(2);
    apply("repeated", &twice, false).unwrap();
    assert_eq!(read("repeated", "/z"), "old\nnew\nnew\n");
    let mismatch = apply("refused", &(twice + &section("z", append)), false).unwrap_err();
    assert_eq!(mismatch.code, "Conflict");
    assert_eq!(head(), initial);
    fork("ordered");
    let op = |name: &str| {
        change(
            "patch",
            &[("path", name), ("action", "modify"), ("patch", append)],
        )
    };
    listed(&opened, "ordered", &[op("/a"), op("/z")]).unwrap();
    assert_eq!(read("ordered", "/a"), "old\nnew\nnew\n");
    opened.stop();
}

#[test]
fn sqlite_patch_links() {
    patch_links(&mut Store::sqlite("patch-links"));
}

#[test]
fn postgresql_patch_links() {
    let _turn = rt::postgresql_turn();
    if let Some(mut store) = Store::postgresql("patchlinks") {
        patch_links(&mut store);
    }
}
