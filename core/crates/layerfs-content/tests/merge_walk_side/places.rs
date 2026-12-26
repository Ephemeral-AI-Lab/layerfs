//! Where entries end when both sides move, delete, replace or make folders
//! again. No merge may refuse: neither walk, nor the publication lane, nor
//! with the sides exchanged. What one side wrote is in the result, or a
//! conflict says so; a folder both sides hold always is.

use super::*;

/// Runs steps on a tree, separated by `;`: `mk PATH`, `wr PATH TEXT`,
/// `sy PATH TARGET`, `rm PATH`, `mv FROM TO` (in the place of what is there),
/// `ln FILE PATH`, `ch PATH MODE` and `to PATH`, which gives it a new time.
fn run(model: &mut Model, script: &str) {
    for step in script.split(';') {
        match step.split_whitespace().collect::<Vec<_>>()[..] {
            ["mk", path] => model.mkdir(path),
            ["wr", path, text] => model.write(path, &format!("{text}\n")),
            ["sy", path, target] => model.symlink(path, target),
            ["rm", path] => model.rm(path),
            ["mv", from, to] => model.mv(from, to),
            ["ln", file, path] => model.link(file, path),
            ["ch", path, mode] => model.chmod(path, u32::from_str_radix(mode, 8).expect("mode")),
            ["to", path] => model.touch(path),
            [] => model,
            _ => panic!("{step}"),
        };
    }
}

/// A merge on one line: `/folder/`, `/file=text`, `/symlink=target`, a mode
/// that is not the usual one in brackets, `&` after a file with several names,
/// `?` for one with conflict markers; after `!`, the conflicts; after `~`, what
/// a rule decided and for which side.
pub(super) fn line(pool: &Pool, outcome: &MergeOutcome) -> String {
    let mut shown = Vec::new();
    for entry in dump(pool, outcome.root).into_iter().skip(1) {
        let parts: Vec<&str> = entry.splitn(6, ' ').collect();
        let [path, kind, mode, _time, _form, body] = parts[..] else {
            panic!("{entry}");
        };
        let usual = [
            ("Directory", "755"),
            ("RegularFile", "644"),
            ("Symlink", "777"),
        ];
        let mode = (!usual.contains(&(kind, mode))).then(|| format!("({mode})"));
        let mode = mode.unwrap_or_default();
        if kind == "Directory" {
            shown.push(format!("{path}/{mode}"));
            continue;
        }
        let text = match body.split('"').nth(1).expect("text") {
            marked if marked.contains("<<<<<<<") => "?".to_owned(),
            text => text.trim_end_matches("\\n").to_owned(),
        };
        let linked = if body.contains(" link=") { "&" } else { "" };
        shown.push(format!("{path}{mode}={text}{linked}"));
    }
    if !outcome.conflicts.is_empty() {
        shown.push("!".to_owned());
        let named = outcome.conflicts.iter();
        shown.extend(named.map(|conflict| format!("{}:{}", conflict.path, conflict.kind.as_str())));
    }
    if !outcome.lww.is_empty() {
        shown.push("~".to_owned());
        let side = |ours| if ours { "ours" } else { "theirs" };
        let ruled = outcome.lww.iter();
        shown.extend(ruled.map(|ruled| format!("{}:{}", ruled.path, side(ruled.kept_ours))));
    }
    shown.join(" ")
}

/// The trees after `[base, ours, theirs]`'s steps. What follows `>` in the
/// base's came after it, but before the sides parted: the base is older than
/// their last common tree, as after merges both ways between two Branches.
fn trees([base, ours, theirs]: [&str; 3]) -> [Model; 3] {
    let mut seed = Model::new();
    let (base, shared) = base.split_once('>').unwrap_or((base, ""));
    run(&mut seed, base);
    let mut common = seed.fork(5_000, 1_500_000);
    run(&mut common, shared);
    let mut left = common.fork(10_000, 2_000_000);
    let mut right = common.fork(20_000, 3_000_000);
    run(&mut left, ours);
    run(&mut right, theirs);
    [seed, left, right]
}

/// Merges `[base, ours, theirs]`, walking either side and in the lane, and
/// checks that every folder both sides hold is in each result. Answers the
/// merge's and the lane's.
pub(super) fn merges(name: &str, [base, ours, theirs]: [&Model; 3]) -> (Pool, [MergeOutcome; 2]) {
    let pool = Pool::default();
    let roots = roots(&pool, base, ours, theirs);
    same_merge(name, &pool, roots, RulesFrom::Ours);
    let walked = merge(&pool, roots, WalkSide::Ours, RulesFrom::Ours).expect("merge");
    let hints = Hints::of(&[base, theirs]);
    let folders = |model: &Model| -> BTreeSet<u64> {
        let held = model.reachable().into_iter();
        held.filter(|serial| model.dirs.contains_key(serial))
            .collect()
    };
    let both = &folders(ours) & &folders(theirs);
    let holds_both = |outcome: &MergeOutcome, how: &str| {
        let mut read = FilesystemRead::new(&pool, outcome.root).expect("reader");
        let held = entries(&mut read).into_iter().map(|(_, serial)| serial);
        let gone = &both - &held.collect();
        assert!(
            gone.is_empty(),
            "{name}: {how} without a folder both sides hold: {gone:?}\n{}",
            inputs(&pool, roots)
        );
    };
    holds_both(&walked.outcome, "merged");
    let laned = lane(&pool, roots, &hints, WalkSide::Theirs).unwrap_or_else(|error| {
        panic!(
            "{name}: the lane refused {error:?}\n{}",
            inputs(&pool, roots)
        )
    });
    holds_both(&laned, "in the lane");
    (pool, [walked.outcome, laned])
}

/// [`merges`] on one line. The lane gives the same, but names on the side it
/// walks and so may report a conflict elsewhere.
fn merged(name: &str, trees: [&Model; 3]) -> String {
    let (pool, [walked, laned]) = merges(name, trees);
    let shown = line(&pool, &walked);
    if walked.conflicts.is_empty() {
        assert_eq!(line(&pool, &laned), shown, "{name}: in the lane");
    } else {
        assert!(
            !laned.conflicts.is_empty(),
            "{name}: a conflict in the lane too"
        );
    }
    shown
}

/// Cases of `[base, ours, theirs, result, result with the sides exchanged]`;
/// an empty last one says that the result is the same.
fn check_all(cases: &[[&str; 5]]) {
    for &[base, ours, theirs, result, exchanged] in cases {
        let [b, o, t] = &trees([base, ours, theirs]);
        let name = format!("{base} | {ours} | {theirs}");
        assert_eq!(merged(&name, [b, o, t]), result, "{name}");
        let exchanged = if exchanged.is_empty() {
            result
        } else {
            exchanged
        };
        assert_eq!(merged(&name, [b, t, o]), exchanged, "{name}, exchanged");
    }
}

#[test]
fn a_moved_file_with_another_mode_outlives_its_deletion() {
    check_all(&[
        ["wr /a 1", "mv /a /b; ch /b 600", "rm /a", "/b(600)=1", ""],
        [
            "wr /a 1; mk /d",
            "ln /a /b; ch /a 600",
            "rm /a; wr /a 1",
            "/a(600)=1 /b(600)=1 /d/",
            "",
        ],
    ]);
}

#[test]
fn a_folder_moved_below_a_deleted_one_keeps_it() {
    check_all(&[
        [
            "mk /a; mk /a/b; mk /a/c",
            "mv /a/b /a/c; wr /a/c/d 1",
            "rm /a",
            "/a/ /a/c/ /a/c/d=1",
            "",
        ],
        [
            "mk /a; mk /a/b; mk /a/c",
            "rm /a",
            "wr /a/b/d 1; mv /a/b /a/c/e",
            "/a/ /a/c/ /a/c/e/ /a/c/e/d=1",
            "",
        ],
        [
            "mk /a; mk /a/b; mk /a/c; wr /a/d 1",
            "rm /a; mk /a",
            "mv /a/c /a/b/e",
            "/a/ /a/b/ /a/b/e/",
            "",
        ],
    ]);
}

#[test]
fn a_folder_moved_below_one_that_became_a_file_conflicts() {
    check_all(&[
        [
            "mk /a; mk /a/b",
            "rm /a/b; wr /a/b 1",
            "rm /a; wr /a 2",
            "/a/ /a/b=? ! /a:type /a/b:modify/delete",
            "/a=2 ! /a:type",
        ],
        [
            "mk /a; mk /a/b; wr /a/b/c 1",
            "mv /a/b /a/d",
            "rm /a; wr /a 2",
            "/a/ /a/d/ /a/d/c=1 ! /a:type",
            "/a=2 ! /a:type",
        ],
        [
            "mk /a; mk /b; wr /b/c 1",
            "rm /a; wr /a 2",
            "mv /b/c /a/d",
            "/a=2 /b/ /b/c=1 ! /a:type",
            "/a/ /a/d=1 /b/ ! /a:type",
        ],
    ]);
}

#[test]
fn folders_moved_onto_and_into_each_other() {
    check_all(&[
        [
            "mk /a; mk /b",
            "mv /a /b; mk /b/c",
            "mv /b /a",
            "/a/ /b/ /b/c/",
            "",
        ],
        ["mk /a; mk /b", "mv /b /a/c", "mv /a /b", "/b/ /b/c/", ""],
        [
            "mk /a; mk /b",
            "mv /a /b",
            "rm /b; wr /a/c 1",
            "/b/ /b/c=1",
            "",
        ],
        [
            "mk /a; mk /b; wr /b/c 1",
            "mv /b /a",
            "rm /b; mk /a/d",
            "/a/ /a/c=1 /a/d/",
            "",
        ],
        [
            "mk /a; mk /b; mk /a/c",
            "mv /a /b",
            "wr /b/d 1; rm /a",
            "/b/ /b/c/ /b/d=1",
            "",
        ],
        [
            "mk /a; mk /a/b; wr /a/b/x 1",
            "mv /a/b /a/c",
            "mv /a /d",
            "/d/ /d/c/ /d/c/x=1",
            "",
        ],
        [
            "mk /a; mk /b; mk /c",
            "mv /a /c/d",
            "mv /b /c; mv /a /c/d",
            "/c/ /c/d/",
            "",
        ],
    ]);
}

#[test]
fn a_file_at_the_place_of_a_folder_moved_twice() {
    check_all(&[
        [
            "mk /a",
            "mv /a /b",
            "wr /b 1; mv /a /c",
            "/b=1 /c/ ! /b:type",
            "/b=1 /c/ ! /b:type /c:type",
        ],
        [
            "mk /a; mk /a/b",
            "mv /a/b /c",
            "wr /c 1; mv /a /d",
            "/c/ /d/ ! /c:type",
            "/c=1 /d/ /d/b/ ! /c:type",
        ],
    ]);
}

#[test]
fn a_new_file_goes_with_the_folder_a_file_replaced() {
    check_all(&[
        ["mk /a", "wr /a/b 1", "rm /a; wr /a 2", "/a=2", ""],
        [
            "mk /a; wr /a/b 1",
            "rm /a/b; wr /a/b 1; wr /a/c 2",
            "rm /a; wr /a 3",
            "/a=3",
            "",
        ],
    ]);
}

/// Each lost what one side put there, and reported nothing.
#[test]
fn what_a_side_put_into_a_folder_the_other_changed_is_kept() {
    check_all(&[
        // Deleted, against made again.
        [
            "mk /a; wr /a/x 1",
            "rm /a",
            "rm /a; mk /a; wr /a/new 2",
            "/a/ /a/new=2",
            "",
        ],
        // Made again, against an edit in it.
        [
            "mk /a; wr /a/x 1",
            "rm /a; mk /a; wr /a/new 2",
            "wr /a/x 3",
            "/a/ /a/new=2 /a/x=? ! /a/x:delete/modify",
            "/a/ /a/new=2 /a/x=? ! /a/x:modify/delete",
        ],
        [
            "mk /a; wr /a/x 1",
            "rm /a; mk /a; wr /a/x 2",
            "ch /a/x 600",
            "/a/ /a/x(600)=2",
            "",
        ],
        // Moved over an empty folder the other side deleted.
        [
            "mk /a; wr /a/x 1; mk /b",
            "mv /a /b",
            "rm /b",
            "/b/ /b/x=1",
            "",
        ],
        // Moved to where the other side made a folder.
        [
            "mk /build; wr /build/x 1",
            "mk /out; wr /out/y 2",
            "mv /build /out",
            "/build/ /build/x=1 /out/ /out/y=2 ! /out:type",
            "",
        ],
        [
            "mk /a; wr /a/x 1; mk /b",
            "wr /b/new 2",
            "mv /a /b",
            "/a/ /a/x=1 /b/ /b/new=2 ! /b:type",
            "",
        ],
        ["mk /a; wr /a/x 1", "mk /b", "mv /a /b", "/b/ /b/x=1", ""],
    ]);
}

/// An entry moved out of a folder and back into it, once it was made again, is
/// in another folder.
#[test]
fn what_a_side_put_back_into_a_folder_it_made_again_is_kept() {
    const AGAIN: &str = "mv /a/x /t; rm /a; mk /a; mv /t /a/x";
    let changed = |step: &str| format!("{AGAIN}; {step}");
    check_all(&[
        ["mk /a; wr /a/x 1", "rm /a/x", AGAIN, "/a/ /a/x=1", ""],
        [
            "mk /a; mk /a/x",
            "rm /a/x",
            &changed("wr /a/x/new 1"),
            "/a/ /a/x/ /a/x/new=1",
            "",
        ],
        [
            "mk /a; wr /a/x 1",
            "rm /a/x; wr /a/x 1",
            &changed("wr /a/x 2"),
            "/a/ /a/x=2",
            "",
        ],
        [
            "mk /a; wr /a/x 1",
            "rm /a/x; wr /a/x 3",
            &changed("wr /a/x 2"),
            "/a/ /a/x=? ! /a/x:content",
            "",
        ],
        // A folder moved there in place of the old one.
        [
            "mk /a; mk /m; mk /a/x; mk /m/y",
            "rm /a/x; rm /m",
            "mv /a/x /m/x; rm /a; mv /m /a; wr /a/x/new 1",
            "/a/ /a/x/ /a/x/new=1 /a/y/",
            "",
        ],
        // The other name of a file in it.
        [
            "mk /a; mk /a/d; wr /a/f 1; ln /a/f /h",
            "rm /h; wr /h 3; rm /a; mk /a",
            "mk /a/d/new; ch /h 600",
            "/a/ /a/d/ /a/d/new/ /h(600)=3",
            "",
        ],
    ]);
}

/// A program that saves a file by writing a new one over it changes the file
/// as one that writes in place does.
#[test]
fn an_edit_in_a_folder_that_became_a_file_conflicts() {
    for edit in ["wr /a/x 3", "rm /a/x; wr /a/x 3", "rm /a; mk /a; wr /a/x 3"] {
        let [b, o, t] = &trees(["mk /a; wr /a/x 1", "rm /a; wr /a 2", edit]);
        assert_eq!(merged(edit, [b, o, t]), "/a=2 ! /a:type");
        let exchanged = merged(edit, [b, t, o]);
        assert!(exchanged.starts_with("/a/ /a/x="), "{exchanged}");
        assert!(exchanged.contains("! /a:type"), "{exchanged}");
    }
    check_all(&[[
        "mk /a; mk /a/b; wr /a/b/c 1",
        "rm /a; wr /a 2",
        "wr /a/b/c 3; ln /a/b/c /a/b/d",
        "/a=2 ! /a:type",
        "/a/ /a/b/ /a/b/c=?& /a/b/d=?& ! /a:type /a/b/c:modify/delete",
    ]]);
}

#[test]
fn an_edited_file_with_another_new_name_against_one_written_again() {
    check_all(&[
        [
            "wr /c 1",
            "ln /c /d; wr /c 2",
            "rm /c; wr /c 1",
            "/c=2& /d=2&",
            "",
        ],
        [
            "wr /c 1",
            "ln /c /d; wr /c 2",
            "rm /c; wr /c 3",
            "/c=? /d=2 ! /c:content",
            "",
        ],
        [
            "mk /a; wr /a/b 1",
            "rm /a; mk /a; wr /a/b 1",
            "wr /a/b 2; ln /a/b /c",
            "/a/ /a/b=2& /c=2&",
            "",
        ],
    ]);
}

/// Both sides made a folder again, or one moved it, and one put back what it
/// had held. It is where that side put it, once.
#[test]
fn what_a_side_put_back_is_merged_with_the_folder_made_again_there() {
    check_all(&[
        [
            "mk /a; mk /a/c; wr /a/c/f 1",
            "mv /a /b; mk /a",
            "mv /a /t; mk /a; mv /t/c /a/c; rm /t",
            "/a/ /a/c/ /a/c/f=1 /b/",
            "",
        ],
        [
            "mk /a; mk /a/c; wr /a/c/f 1",
            "mv /a /b; mk /a",
            "mv /a /t; mk /a; mv /t/c /a/c; rm /t; wr /a/c/f 2",
            "/a/ /a/c/ /a/c/f=2 /b/",
            "",
        ],
        [
            "mk /a; mk /a/c; wr /a/c/f 1",
            "mv /a /b; mk /a; wr /b/c/f 3",
            "mv /a /t; mk /a; mv /t/c /a/c; rm /t; wr /a/c/f 2",
            "/a/ /a/c/ /a/c/f=? /b/ ! /b/c/f:content",
            "/a/ /a/c/ /a/c/f=? /b/ ! /a/c/f:content",
        ],
        [
            "mk /a; wr /a/x 1",
            "mv /a /b; mk /a",
            "mv /a /t; mk /a; mv /t/x /a/x; rm /t; wr /a/x 2",
            "/a/ /a/x=2& /b/ /b/x=2&",
            "",
        ],
        [
            "mk /a; mk /a/x; wr /a/y 1",
            "mv /a/x /q; wr /a/y 3",
            "mv /a /t; mk /a; mv /t/x /a/x; rm /t",
            "/a/ /a/y=? /q/ ! /a/y:modify/delete",
            "/a/ /a/y=? /q/ ! /a/y:delete/modify",
        ],
        [
            "mk /c; mk /c/b; mk /c/d",
            "mv /c /t; mk /c; mv /t/b /c/b; rm /t",
            "mv /c/d /t; mv /c /t/d; mv /t /c",
            "/c/ /c/b/ /c/d/",
            "",
        ],
    ]);
}

/// Theirs put the file of the base back into the folder it made again, at the
/// name where ours has another one now. That is there, and the old one where ours
/// moved it: the name in the new folder is the base's, not one theirs added.
#[test]
fn a_file_moved_onto_one_the_other_side_put_back() {
    check_all(&[
        [
            "mk /b; wr /b/b 5; wr /b/a 104",
            "mv /b/b /b/c; mv /b/a /b/b; ch /b/b 600",
            "mv /b /zt; mk /b; mv /zt/b /b/b; rm /zt",
            "/b/ /b/b(600)=104 /b/c=5",
            "",
        ],
        [
            "mk /b; wr /b/b 5; wr /b/a 104",
            "mv /b/b /b/c; mv /b/a /b/b; to /b/b",
            "mv /b /zt; mk /b; mv /zt/b /b/b; rm /zt",
            "/b/ /b/b=104 /b/c=5",
            "",
        ],
        [
            "mk /b; wr /b/b 5; wr /a 104",
            "mv /b/b /b/c; mv /a /b/b; ch /b/b 600",
            "mv /b /zt; mk /b; mv /zt/b /b/b; rm /zt; rm /a",
            "/b/ /b/b(600)=104 /b/c=5",
            "",
        ],
        [
            "mk /b; wr /b/b 5; mk /s; wr /s/k 104",
            "mv /b/b /b/c; mv /s/k /b/b; ch /b/b 600",
            "mv /b /zt; mk /b; mv /zt/b /b/b; rm /zt; rm /s/k",
            "/b/ /b/b(600)=104 /b/c=5 /s/",
            "",
        ],
        [
            "mk /b; wr /b/b 5; wr /b/a 104",
            "mv /b/b /b/c; mv /b/a /b/b; ch /b/b 600",
            "mv /b /zt; mk /b; mv /zt/b /b/b; rm /zt; wr /b/a 104",
            "/b/ /b/b(600)=104 /b/c=5",
            "",
        ],
        [
            "mk /b; wr /b/b 5; wr /b/a 104",
            "mv /b /zt; mk /b; mv /zt/b /b/c; mv /zt/a /b/b; rm /zt; ch /b/b 600",
            "mv /b /zt; mk /b; mv /zt/b /b/b; rm /zt",
            "/b/ /b/b(600)=104 /b/c=5",
            "",
        ],
        [
            "mk /b; wr /b/b 5; wr /b/a 104; ln /b/b /k",
            "mv /b/b /b/c; mv /b/a /b/b; ch /b/b 600",
            "mv /b /zt; mk /b; mv /zt/b /b/b; rm /zt",
            "/b/ /b/b(600)=104 /b/c=5& /k=5&",
            "",
        ],
        [
            "mk /b; sy /b/b t; wr /a 104",
            "mv /a /zs; mv /b/b /a; mv /zs /b/b; wr /b/b 104",
            "mv /b /zt; mk /b; mv /zt/b /b/b; rm /zt; rm /a; wr /a 104",
            "/a=t /b/ /b/b=104",
            "",
        ],
    ]);
}

/// One side deleted a folder and made it again; the other put the old one back
/// into the folder above, made again: what it changed below is kept, what it
/// did not is deleted.
#[test]
fn what_is_new_below_a_folder_the_other_side_made_again_is_kept() {
    check_all(&[
        [
            "mk /b; mk /b/a; mk /b/a/d; wr /b/a/d/old 1",
            "rm /b/a; mk /b/a",
            "mv /b /t; mk /b; mv /t/a /b/a; rm /t; wr /b/a/d/n 8",
            "/b/ /b/a/ /b/a/d/ /b/a/d/n=8",
            "",
        ],
        [
            "mk /b; mk /b/a; mk /b/a/d; wr /b/a/d/old 1",
            "rm /b/a; mk /b/a",
            "mv /b /t; mk /b; mv /t/a /b/a; rm /t; wr /b/a/d/old 8",
            "/b/ /b/a/ /b/a/d/ /b/a/d/old=? ! /b/a/d/old:delete/modify",
            "/b/ /b/a/ /b/a/d/ /b/a/d/old=? ! /b/a/d/old:modify/delete",
        ],
        [
            "mk /b; mk /b/a; wr /b/a/old 1",
            "rm /b/a; mk /b/a; wr /b/a/old 3",
            "mv /b /t; mk /b; mv /t/a /b/a; rm /t; wr /b/a/old 8",
            "/b/ /b/a/ /b/a/old=? ! /b/a/old:content",
            "",
        ],
        [
            "mk /a; mk /a/z; mk /a/z/k; wr /a/z/k/f 1",
            "mv /a /t; mk /a; mv /t/z /a/z; rm /t",
            "rm /a/z; mk /a/z",
            "/a/ /a/z/",
            "",
        ],
    ]);
}

/// Each refused the merge, or lost a folder of one side.
#[test]
fn folders_moved_into_ones_made_again() {
    check_all(&[
        [
            "mk /c; mk /c/u; mk /c/u/a; mk /c/v",
            "rm /c; mk /c",
            "mv /c/v /t; mv /c /t/v; mv /t /c; mv /c/v/u /c/u",
            "/c/ /c/u/ /c/u/a/ /c/v/",
            "",
        ],
        [
            "mk /d; mk /d/a; mk /d/l",
            "mv /d/l /t; mv /d /t/d; mv /t /d; mv /d/d/a /d/a; mk /d/a/n",
            "rm /d; mk /d",
            "/d/ /d/a/ /d/a/n/ /d/d/",
            "",
        ],
        [
            "mk /u; mk /u/d; mk /u/d/a; mk /u/d/q",
            "mv /u/d /t; mk /u/d; mv /t/a /u/d/a; rm /t",
            "wr /u/d/a/x 1; mv /u/d/q /t; mv /u/d /t/q; mv /t /u/d",
            "/u/ /u/d/ /u/d/a/ /u/d/a/x=1 /u/d/q/",
            "",
        ],
        [
            "mk /b; mk /b/e; mk /d; mk /d/e; wr /b/e/x 1",
            "rm /d; mv /b /d",
            "rm /b; rm /d; mk /d",
            "/d/ /d/e/ /d/e/x=1",
            "",
        ],
        [
            "mk /a; mk /a/c; mk /a/c/b; mk /c; mk /c/b; wr /c/b/e 7",
            "mv /a/c /t; mk /a/c; mv /t/b /a/c/b; rm /t; rm /c",
            "mv /a/c /a/d; mv /c /a/c",
            "/a/ /a/c/ /a/c/b/ /a/c/b/e=7 /a/d/ /a/d/b/ ! /a/c/b:type",
            "",
        ],
        [
            "mk /a; mk /a/b; mk /b; wr /b/f 1",
            "mv /a/b /t; mk /a/b; rm /t; mv /b /a/b",
            "rm /a; mk /a",
            "/a/ /a/b/ /a/b/f=1",
            "",
        ],
    ]);
}

/// The base does not have the folder: the side that holds it where the base
/// had another one, which is gone, did not move it. Else both places are a
/// conflict.
#[test]
fn a_base_older_than_a_folder_both_sides_hold() {
    check_all(&[
        ["mk /d > rm /d; mk /d", "", "mv /d /e", "/e/", ""],
        [
            "mk /d; wr /d/x 1 > rm /d; mk /d; wr /d/x 2",
            "wr /d/x 3",
            "mv /d /e",
            "/e/ /e/x=? ! /d/x:add/add",
            "/e/ /e/x=? ! /e/x:add/add",
        ],
        ["> mk /d", "mv /d /e", "", "/d/ ! /e:type", "/e/ ! /d:type"],
        [
            "> mk /d; wr /d/f 1",
            "mv /d /e",
            "mv /d /g; wr /g/f 2",
            "/g/ /g/f=? ! /e:type /e/f:add/add",
            "/e/ /e/f=? ! /g:type /g/f:add/add",
        ],
        [
            "mk /a > mk /a/x",
            "",
            "mv /a/x /t; mv /a /t/a",
            "/t/ /t/a/ ! /a/x:type",
            "/a/ /a/x/ ! /t:type /t/a:type",
        ],
        [
            "mk /b; mk /b/e; mk /d; mk /d/e > rm /d; mv /b /d",
            "",
            "rm /d; mk /d",
            "/d/ /d/e/",
            "",
        ],
        [
            "mk /i; mk /i/b; mk /a; mk /a/b; mk /i/b/a > rm /a; mv /i /a",
            "rm /a; mk /a",
            "",
            "/a/ /a/b/ /a/b/a/",
            "",
        ],
        [
            "mk /u; mk /u/q > mv /u /a; rm /a/q; mk /a/q",
            "",
            "mv /a/q /q; rm /a; mk /a",
            "/a/ /q/",
            "",
        ],
        [
            "mk /h; mk /f > mv /h /f/i; rm /f; mk /f",
            "mv /f /h",
            "",
            "/f/ ! /h:type",
            "/h/ ! /f:type",
        ],
        [
            "mk /a; mk /b > mk /b/n",
            "rm /a; wr /a 1",
            "mv /b/n /a/n",
            "/a=1 /b/ /b/n/ ! /a:type /b/n:type",
            "/a=1 /b/ /b/n/ ! /a/n:type",
        ],
        [
            "mk /a; mk /b; mk /c > mk /b/n",
            "rm /a; wr /a 1",
            "mv /b/n /a/n; mv /c /b/n",
            "/a=1 /b/ /b/n/ /c/ ! /a:type /b/n:type",
            "/a=1 /b/ /b/n/ /c/ ! /a/n:type /b/n:type",
        ],
    ]);
}

/// Both moved it to one path, but one of them into a folder it had made there.
/// It is at that path, also when an older base does not have it.
#[test]
fn a_folder_both_sides_moved_to_one_path_is_there() {
    check_all(&[
        [
            "mk /a; mk /a/b",
            "mv /a/b /a/c",
            "mv /a/b /a/c; mv /a /z; mk /a; mv /z/c /a/c",
            "/a/ /a/c/ /z/",
            "",
        ],
        [
            "mk /x; mk /c",
            "mv /x /p; mv /c /p/c",
            "mk /p; mv /c /p/c",
            "/p/ /p/c/",
            "",
        ],
        [
            "mk /b; mk /b/a; mk /b/a/d > mv /b/a/d /z; mk /b/a/d",
            "",
            "mv /b/a /z; mk /b/a; mv /z/d /b/a/d; mv /z /b/b",
            "/b/ /b/a/ /b/a/d/ /b/b/ /z/",
            "",
        ],
    ]);
}

/// Both moved it to one path, but into two folders that are at two places now:
/// both sides hold both, or each side made its own.
#[test]
fn folders_at_one_path_in_two_folders_conflict() {
    check_all(&[
        [
            "mk /a; mk /c; wr /c/f 1",
            "mv /a /z; mk /a; mk /a/a; mv /c /a/a/c",
            "mk /a/a; mv /c /a/a/c",
            "/a/ /a/a/ /z/ /z/a/ /z/a/c/ /z/a/c/f=1 ! /a/a/c:type",
            "/a/ /a/a/ /a/a/c/ /a/a/c/f=1 /z/ /z/a/ ! /a/a/c:type",
        ],
        [
            "mk /u; mk /b; mk /c",
            "mv /u /b/u; mv /c /b/c; mv /b /t; mv /t /c",
            "mv /u /c/u",
            "/c/ /c/c/ /c/c/u/ ! /c/u:type",
            "/c/ /c/c/ /c/u/ ! /c/u:type",
        ],
        [
            "mk /d; mk /u; mk /d/b; mk /d/c",
            "mv /u /d/b/u; mv /d/c /d/b/c; mv /d/b /d/c",
            "mv /u /d/c/u",
            "/d/ /d/c/ /d/c/c/ /d/c/c/u/ ! /d/c/u:type",
            "/d/ /d/c/ /d/c/c/ /d/c/u/ ! /d/c/u:type",
        ],
    ]);
}

/// The rule gives the file to its deletion, or to the folder in its place, and
/// the merge says so, once: whether its folder goes too, or is kept because the
/// other side moved it, whether the file was edited or replaced, and whether its
/// folder or the other side's is another one than the base's.
#[test]
fn a_file_that_a_rule_drops_is_reported() {
    check_all(&[
        [
            "wr /.lww a; mk /d; wr /d/a 1; wr /d/b 2",
            "mv /d/b /d/a",
            "rm /d; to /",
            "/.lww=a ~ /d/a:theirs",
            "/.lww=a ~ /d/a:ours",
        ],
        [
            "wr /.lww /a; mk /d",
            "wr /a 2",
            "mk /a; mv /d /a/d",
            "/.lww=/a /a/ /a/d/ ~ /a:theirs",
            "/.lww=/a /a/ /a/d/ ~ /a:ours",
        ],
        [
            "wr /.lww f; mk /d; wr /d/f 2",
            "wr /d/f 3",
            "rm /d; to /",
            "/.lww=f ~ /d/f:theirs",
            "/.lww=f ~ /d/f:ours",
        ],
        [
            "wr /.lww f; mk /d; mk /d/e; wr /d/e/f 2",
            "mv /d/e /d/g; wr /d/g/f 3",
            "rm /d; to /",
            "/.lww=f /d/ /d/g/ ~ /d/g/f:theirs",
            "/.lww=f /d/ /d/g/ ~ /d/g/f:ours",
        ],
        [
            "wr /.lww f; mk /d; mk /d/e; wr /d/e/f 2; wr /d/e/g 2",
            "mv /d/e /d/g; wr /d/g/f 3; wr /d/g/g 3",
            "rm /d; to /",
            "/.lww=f /d/ /d/g/ /d/g/g=? ! /d/g/g:modify/delete ~ /d/g/f:theirs",
            "/.lww=f /d/ /d/g/ /d/g/g=? ! /d/g/g:delete/modify ~ /d/g/f:ours",
        ],
        [
            "wr /.lww a; wr /a 3",
            "wr /a 4",
            "rm /a; mk /a; wr /a/a 7; to /a",
            "/.lww=a /a/ /a/a=7 ~ /a:theirs",
            "/.lww=a /a/ /a/a=7 ~ /a:ours",
        ],
        [
            "wr /.lww f; mk /d; mk /d/e; wr /d/e/f 2",
            "mv /d/e /d/g; rm /d/g/f; wr /d/g/f 3",
            "rm /d; to /",
            "/.lww=f /d/ /d/g/ ~ /d/g/f:theirs",
            "/.lww=f /d/ /d/g/ ~ /d/g/f:ours",
        ],
        [
            "wr /.lww /a; mk /a; wr /a/b 101",
            "rm /a/b; wr /a/b 103; wr /a/c 5",
            "rm /a; wr /a 104",
            "/.lww=/a /a=104 ~ /a/b:theirs",
            "/.lww=/a /a=104 ~ /a/b:ours",
        ],
        [
            "wr /.lww /a; mk /a; wr /a/b 101",
            "rm /a/b; wr /a/b 103; mk /a/a",
            "rm /a; wr /a 104",
            "/.lww=/a /a=104 ~ /a/b:theirs",
            "/.lww=/a /a=104 ~ /a/b:ours",
        ],
        [
            "wr /.lww b; mk /a; wr /a/b 101",
            "rm /a/b; wr /a/b 102; ln /a/b /a/a",
            "rm /a; wr /a 105",
            "/.lww=b /a=105 ~ /a/b:theirs",
            "/.lww=b /a=105 ~ /a/b:ours",
        ],
        [
            "wr /.lww *; mk /c; wr /c/a 4",
            "rm /c; mk /c; wr /c/a 8",
            "rm /c; wr /c 13",
            "/.lww=* /c=13 ~ /c/a:theirs",
            "/.lww=* /c=13 ~ /c/a:ours",
        ],
        [
            "wr /.lww *; mk /c; wr /c/a 4",
            "rm /c; mk /c; wr /c/a 8",
            "mv /c /b; wr /c 13",
            "/.lww=* /b/ /b/a=4 /c=13 ~ /c/a:theirs",
            "/.lww=* /b/ /b/a=4 /c=13 ~ /c/a:ours",
        ],
        [
            "wr /.lww a; mk /c; mk /c/d; wr /c/d/a 4",
            "rm /c/d; mk /c/d; wr /c/d/a 8",
            "rm /c; wr /c 13",
            "/.lww=a /c=13 ~ /c/d/a:theirs",
            "/.lww=a /c=13 ~ /c/d/a:ours",
        ],
        [
            "wr /.lww a; mk /c; wr /c/a 4; wr /c/b 1",
            "rm /c; mk /c; wr /c/a 8; wr /c/n 2",
            "rm /c; wr /c 13",
            "/.lww=a /c=13 ~ /c/a:theirs",
            "/.lww=a /c=13 ~ /c/a:ours",
        ],
        [
            "wr /.lww b; mk /c; mk /a; mk /a/d; wr /c/b 3",
            "wr /c/b 102",
            "mv /a/d /z0; mv /z0 /c; wr /c/b 104",
            "/.lww=b /a/ /c/ /c/b=104 ~ /c/b:theirs",
            "/.lww=b /a/ /c/ /c/b=104 ~ /c/b:ours",
        ],
        [
            "wr /.lww b; mk /c; mk /a; mk /a/d; wr /c/b 3; wr /a/d/b 9",
            "wr /c/b 102",
            "mv /a/d /z0; mv /z0 /c; to /c/b",
            "/.lww=b /a/ /c/ /c/b=9 ~ /c/b:theirs",
            "/.lww=b /a/ /c/ /c/b=9 ~ /c/b:ours",
        ],
        [
            "wr /.lww /c; mk /c; wr /c/b 104",
            "rm /c/b; mk /c/b; ch /c/b 600",
            "rm /c; wr /c 105",
            "/.lww=/c /c=105 ~ /c/b:theirs",
            "/.lww=/c /c=105 ~ /c/b:ours",
        ],
    ]);
}

/// An entry both sides hold can return to its folder: `/d0/d3` is one of ours
/// only once `d23` does. A rule must not take the folder away again, whichever
/// side's it is. A name only added to a file, which has its own, does not keep
/// the folder.
#[test]
fn a_rule_takes_no_folder_that_holds_an_entry_of_both_sides() {
    check_all(&[
        [
            "wr /.lww /a; mk /d",
            "mk /a; mv /d /a/d",
            "wr /a 2",
            "/.lww=/a /a/ /a/d/ ! /a:type",
            "/.lww=/a /a=2 /d/ ! /a:type",
        ],
        [
            "wr /.lww *3; mk /d0; mk /d0/d3; mk /d5; mk /d0/d3/d23",
            "rm /d5; wr /d5 1",
            "mv /d0/d3/d23 /d5/d13; rm /d0/d3; wr /d0/d3 2",
            "/.lww=*3 /d0/ /d0/d3/ /d0/d3/d23/ /d5=1 ! /d0/d3:type /d5:type",
            "/.lww=*3 /d0/ /d0/d3=2 /d5/ /d5/d13/ ! /d5:type",
        ],
        [
            "wr /.lww *; mk /f; mk /f/a; mk /f/b; wr /f/a/x 1",
            "mv /f/a /t; mv /f/b /f/a; mv /t /f/b; wr /f/a/n 2",
            "rm /f/a; wr /f/a t",
            "/.lww=* /f/ /f/a/ /f/a/n=2 /f/b/ /f/b/x=1 ! /f/a:type /f/b:type ~ /f/a:theirs",
            "/.lww=* /f/ /f/a=t /f/b/ /f/b/n=2 ! /f/b:type ~ /f/a:ours",
        ],
        [
            "wr /.lww *; mk /q; mk /b; mk /a; wr /a/x 1",
            "rm /a/x; mv /b /a/x; mk /b; mv /q /b/q",
            "rm /a/x; mk /b/n",
            "/.lww=* /a/ /a/x/ /a/x/n/ /b/ /b/q/ ! /b:type ~ /a/x:theirs",
            "/.lww=* /a/ /b/ /b/n/ /q/ ! /b:type ~ /a/x:ours",
        ],
        [
            "wr /.lww /c/f; mk /c; wr /c/f 2; mk /f; mk /a; mk /a/u; mk /b; wr /b/x 1",
            "rm /c/f; mv /a/u /f/u; mv /f /c/f; mv /b /a/u",
            "rm /f; rm /c/f; to /c",
            "/.lww=/c/f /a/ /a/u/ /a/u/x=1 /c/ /c/f/ /c/f/u/",
            "",
        ],
        [
            "wr /.lww /c/f; mk /c; wr /c/f 2; mk /f; mk /f/u",
            "rm /c/f; mv /f /c/f",
            "rm /c/f; to /c",
            "/.lww=/c/f /c/ /f/ /f/u/ ~ /c/f:theirs",
            "/.lww=/c/f /c/ /f/ /f/u/ ~ /c/f:ours",
        ],
        [
            "wr /.lww /a; wr /k 7",
            "wr /a 3",
            "mk /a; mv /k /a/k",
            "/.lww=/a /a/ /a/k=7 ~ /a:theirs",
            "/.lww=/a /a/ /a/k=7 ~ /a:ours",
        ],
        [
            "wr /.lww /a; mk /k; wr /k/f 7",
            "mk /a; mv /k /a/k; wr /a/n 8",
            "wr /a 3",
            "/.lww=/a /a/ /a/k/ /a/k/f=7 /a/n=8 ! /a:type",
            "/.lww=/a /a=3 /k/ /k/f=7 ! /a:type",
        ],
        [
            "wr /.lww b; wr /a 101; mk /b; mk /b/b",
            "mv /a /b/b/b",
            "rm /b/b; wr /b/b 105",
            "/.lww=b /b/ /b/b/ /b/b/b=101 ! /b/b:type",
            "/.lww=b /a=101 /b/ /b/b=105 ! /b/b:type",
        ],
        [
            "wr /.lww /a; wr /k 7; wr /a 1",
            "rm /a; mk /a; mv /k /a/k",
            "rm /a; to /",
            "/.lww=/a /a/ /a/k=7",
            "",
        ],
        [
            "wr /.lww *; mk /a; wr /b 101",
            "rm /a; wr /a 102",
            "ln /b /a/b; wr /b 103",
            "/.lww=* /a=102 /b=103 ~ /a:ours",
            "/.lww=* /a=102 /b=103 ~ /a:theirs",
        ],
    ]);
}

/// A folder both sides hold is in the result, at one of its places: a rule
/// does not take the last one.
#[test]
fn a_rule_does_not_take_the_last_place_of_a_folder() {
    check_all(&[
        [
            "wr /.lww *; mk /c; mk /c/c; mk /c/a; wr /c/c/b 103",
            "mv /c/c /zt; rm /zt; mv /c/a /z1; mv /c /z2; mv /z1 /a; mk /b; mv /z2 /b/b",
            "mv /c/a /z4; mv /c/c /z6; mv /c /z7; mv /z4 /b; mv /z6 /a; mv /z7 /a/b",
            "/.lww=* /a/ /b/ /b/b/ ! /a:type /b:type /b/b:type ~ /a/b:ours",
            "/.lww=* /a/ /b/ /b/b/ ! /a/b:type /b:type",
        ],
        [
            "wr /.lww b; wr /a 104; mk /b; wr /b/b 105; mk /b/a",
            "mv /b/a /z0; rm /b; mk /b; mv /z0 /b/a; wr /a 107",
            "mv /b/a /zt; mk /b/a; mv /zt /b/a/b; mv /b/a/b /z0; mv /b/a /z1; mv /a /z3; mv /b /z4; mv /z3 /b; mv /z1 /a; mv /z4 /a/a; mv /z0 /a/a/b",
            "/.lww=b /a=107 /b/ /b/a/ ! /a:type ~ /a/a/b:ours /b:ours",
            "/.lww=b /a/ /a/a/ /a/a/b/ /b=107",
        ],
        [
            "wr /.lww /b/**; mk /a; mk /a/b; wr /a/b/b 103; wr /a/a 104",
            "mv /a/a /z0; mv /a/b /z1; mv /z1 /a/a; mv /z0 /b; mv /a /z0; mv /b /z1; mv /z0 /b; mv /z1 /a",
            "mv /a/b/b /z0; mv /a/b /z1; mv /a /z2; mk /a; mv /z1 /a/b; rm /z2; mv /z0 /b",
            "/.lww=/b/** /a=104 /b/ /b/a/ /b/a/b=103 ! /b:type",
            "/.lww=/b/** /a/ /a/b/ /b=103 ! /a:type /b:type",
        ],
        [
            "wr /.lww *; mk /a; mk /b; wr /a/a 102; mk /b/b",
            "mv /a /zt; mk /a; mv /zt /a/a; rm /b; wr /b 104",
            "mv /b/b /zs; mv /a /b/b; mv /zs /a",
            "/.lww=* /a/ /a/a/ /a/a/a=102 /b=104 ! /a/a:type /b:type",
            "/.lww=* /a/ /b/ /b/b/ /b/b/a=102 ! /b:type /b/b:type ~ /a/a:ours",
        ],
        [
            "wr /.lww /a; mk /a; mk /a/b; wr /a/b/a 104; wr /a/a 105",
            "mv /a/a /z2; mv /a/b /z3; mv /a /z4; mk /b; mk /a; mv /z3 /b/b",
            "mv /a/b/a /z0; mv /a/b /z2; mv /z2 /a/a; mv /z0 /b",
            "/.lww=/a /a/ /b/ /z2=105 /z4/ /z4/a/ /z4/a/a=104 ! /b:type /b/b:type /z4/a:type",
            "/.lww=/a /a/ /b=104 /z2=105 /z4/ /z4/a/ ! /a/a:type /b:type",
        ],
    ]);
}

/// While it has its other place, a rule takes a name from it, whichever side
/// moved it there.
#[test]
fn a_rule_takes_a_name_from_a_folder_with_another_place() {
    check_all(&[
        [
            "wr /.lww c; mk /c; mk /c/c; wr /c/a 5",
            "mv /c /z; mk /c; mv /z/c /c/c; rm /z",
            "mv /c/c /c/a",
            "/.lww=c /c/ /c/c/ ~ /c/a:ours",
            "/.lww=c /c/ /c/c/ ~ /c/a:theirs",
        ],
        [
            "wr /.lww /x; mk /d; wr /d/f 1",
            "mv /d /x",
            "wr /x 5",
            "/.lww=/x /d/ /d/f=1 /x=5 ~ /x:theirs",
            "/.lww=/x /d/ /d/f=1 /x=5 ~ /x:ours",
        ],
    ]);
}

/// A rule deletes what one side put into a folder that this side alone holds:
/// what was there goes back, and sends another file back to the folder of the
/// other side that a rule would take. That one is still there.
#[test]
fn a_folder_that_a_file_comes_back_to_has_not_left() {
    check_all(&[
        [
            "wr /.lww *; mk /g; mk /e; wr /g/f 3; mk /g/a; mk /g/a/d; mk /e/h; mk /b; wr /g/a/d/e 5",
            "mv /e/h /x; mv /g/f /y; mv /g/a/d /z; rm /g; wr /g 2; mk /e/g; mv /y /e/h; mv /z /e/g/c; mv /x /e/g/c/e",
            "mv /b /x; mv /e /b; mv /x /e; rm /g/a; mk /g/a",
            "/.lww=* /b/ /b/g/ /b/g/c/ /b/g/c/e/ /b/h=3 /e/ /g=2 ! /e/h:type ~ /e/g/c/e:theirs /e/h:theirs",
            "/.lww=* /b/ /b/g/ /b/g/c/ /b/h/ /e/ /g/ /g/a/ /g/f=3 ! /g:type ~ /b/h:ours /e/g/c/e:ours",
        ],
    ]);
}

/// Theirs moved `/d` to `/a`, which ours keeps, and made a folder in its
/// place: neither name takes the file, and it stays where ours holds it.
#[test]
fn a_file_that_lost_its_new_place_keeps_its_old_one() {
    check_all(&[
        [
            "mk /a; mk /a/a; wr /d 2",
            "rm /a/a; sy /a/a t",
            "rm /a; mv /d /a; mk /d",
            "/a/ /a/a=t /d=2 ! /a:type /a/a:modify/delete /d:type",
            "/a=2 /d/ ! /a:type",
        ],
        [
            "mk /a; mk /a/a; wr /d 2",
            "rm /a/a; sy /a/a t",
            "rm /a; mv /d /a; mk /d; wr /d/n 7",
            "/a/ /a/a=t /d=2 ! /a:type /a/a:modify/delete /d:type",
            "/a=2 /d/ /d/n=7 ! /a:type",
        ],
    ]);
}

/// An empty folder gives way to a file that comes back to its name, but one the
/// other side moved there does not: neither file is where it was put, and that is
/// reported whichever side is ours.
#[test]
fn an_empty_folder_a_side_moved_keeps_its_name() {
    check_all(&[
        [
            "sy /d t; sy /b t; mk /a",
            "rm /d; mk /d; mv /a /d/a",
            "mv /b /zs; mv /zs /d; mk /b",
            "/b=t /d/ /d/a/ ! /b:type",
            "/a/ /b/ /d=t ! /d:type",
        ],
        [
            "mk /b; mk /d; wr /d/c 103; mk /d/b",
            "mv /d/c /z0; mv /d /z1; mv /z1 /b; mv /z0 /d",
            "mv /d/b /z0; mv /d/c /z1; mv /z1 /b; mv /z0 /d",
            "/b/ /b/b/ /d=103 ! /b:type /d:type",
            "/b=103 /d/ ! /b:type /d:type",
        ],
    ]);
}

/// Ours' new folder keeps the name theirs moved the file to: the file is back
/// in `/a`, which so holds more than ours added to it, and stays too.
#[test]
fn a_folder_that_a_file_comes_back_to_stays() {
    check_all(&[
        [
            "mk /a; wr /a/a 4",
            "wr /a/n 1; mk /b",
            "mv /a/a /b; rm /a; wr /a 5",
            "/a/ /a/a=4 /a/n=1 /b/ ! /a:type /b:type",
            "/a=5 /b=4 ! /b:type",
        ],
        [
            "mk /a; wr /a/a 4",
            "wr /a/n 1; mk /b",
            "mv /a/a /b; rm /a; sy /a t",
            "/a/ /a/a=4 /a/n=1 /b/ ! /a:type /b:type",
            "/a=t /b=4 ! /b:type",
        ],
    ]);
}

/// Each merged one way, and conflicted or was refused the other.
#[test]
fn a_conflict_does_not_depend_on_which_side_is_ours() {
    check_all(&[
        [
            "mk /c; wr /c/a 3",
            "rm /c/a; mk /c/a",
            "mv /c /z; mk /c; mv /z/a /c/a; rm /z",
            "/c/ /c/a/",
            "",
        ],
        [
            "mk /n; mk /p; wr /p/x 2",
            "rm /p/x; mv /n /p/x",
            "rm /p; mk /p; mv /n /p/x",
            "/p/ /p/x/",
            "",
        ],
        [
            "mk /b; mk /a; wr /a/a 1",
            "rm /a/a; wr /a/a 3; mv /a /b",
            "rm /a; to /b",
            "/b/ /b/a=? ! /b/a:modify/delete",
            "/b/ /b/a=? ! /b/a:delete/modify",
        ],
        [
            "mk /i; mk /i/a; wr /i/a/u 5",
            "rm /i; wr /i 14",
            "mk /i/e; rm /i/a/u; mk /i/a/u",
            "/i=14",
            "",
        ],
    ]);
}

/// Ours' new folder takes the name theirs put the file back at.
#[test]
fn a_file_that_lost_one_name_keeps_the_others() {
    check_all(&[
        [
            "mk /a; wr /a/f 1",
            "mv /a /b; mk /a; mk /a/f",
            "mv /a /t; mk /a; mv /t/f /a/f; rm /t; mk /q; ln /a/f /q/i",
            "/a/ /a/f/ /b/ /b/f=1& /q/ /q/i=1&",
            "",
        ],
        [
            "mk /a; wr /a/f 1",
            "mv /a /b; mk /a; mk /a/f",
            "mv /a /t; mk /a; mv /t/f /a/f; rm /t; ln /a/f /a/i",
            "/a/ /a/f/ /a/i=1& /b/ /b/f=1&",
            "",
        ],
    ]);
}

/// `/c` is a conflict, and the file is where ours holds it: at each of its
/// names, also where theirs put the folder `/d/a`.
#[test]
fn a_file_put_back_has_each_of_its_names() {
    check_all(&[[
        "mk /d; wr /d/c 2 > mk /d/a",
        "mk /c; ln /d/c /c/b; mv /d/a /z; mv /d/c /d/a; mv /z /d/c",
        "ln /d/c /c",
        "/c/ /c/b=2& /d/ /d/a=2& /d/c/ ! /c:type /d/a:type /d/c:type",
        "/c=2& /d/ /d/a/ /d/c=2& ! /c:type /d/a:type /d/c:type",
    ]]);
}

/// `/u` stays for the new file in it, so `s` goes back into `/t/q/p`, which one
/// side deleted: that stays too, although `/t/q` was made again.
#[test]
fn a_folder_put_back_keeps_the_ones_it_was_in() {
    check_all(&[[
        "mk /t; mk /t/q; mk /t/q/p; mk /t/q/p/s; wr /t/q/p/s/x 9; mk /u \
         > mv /t /z; mk /t; mv /z/q /t/q",
        "rm /u; mv /t/q/p/s /u; rm /t; mk /t; mk /t/q",
        "wr /u/n 3",
        "/t/ /t/q/ /t/q/p/ /t/q/p/s/ /t/q/p/s/x=9 /u/ /u/n=3 /z/ ! /u:type",
        "",
    ]]);
}

#[test]
fn an_edit_of_a_file_the_other_side_moved_onto_a_new_one() {
    check_all(&[
        [
            "wr /f 1",
            "wr /g 1; wr /f 2",
            "mv /f /g",
            "/g=? ! /g:add/add",
            "",
        ],
        [
            "wr /f 1; wr /g 1",
            "wr /f 2; wr /g 5",
            "mv /f /g",
            "/g=? ! /g:content",
            "",
        ],
        [
            "mk /d; wr /d/w 2",
            "wr /d/w 3; mv /d/w /d/l",
            "mv /d/w /d/l; rm /d/l; wr /d/l 3",
            "/d/ /d/l=3",
            "",
        ],
    ]);
}

/// A side changed a name when its own file there is another than the base's, also
/// when the other side's change of that file gives it the bytes the base has
/// there: the two are then files both sides put at the name.
#[test]
fn a_file_moved_onto_another_changes_that_name() {
    check_all(&[
        [
            "wr /config.bak 1; wr /config 2",
            "wr /config.bak 2; wr /config 104",
            "mv /config.bak /config",
            "/config=? ! /config:add/add",
            "",
        ],
        [
            "wr /b 1; wr /a 2",
            "wr /b 2; rm /a; wr /a 104",
            "mv /b /a",
            "/a=? ! /a:add/add",
            "",
        ],
        [
            "wr /b 1; wr /a 2",
            "wr /b 7; wr /a 104",
            "mv /b /a",
            "/a=? ! /a:content",
            "",
        ],
        [
            "wr /b 1; wr /a 2",
            "wr /b 2; wr /a 1",
            "mv /b /a",
            "/a=? ! /a:add/add",
            "",
        ],
        [
            "wr /b 1; wr /a 2",
            "wr /b 2; ch /a 600",
            "mv /b /a",
            "/a(600)=2",
            "",
        ],
        ["wr /b 1; wr /a 2", "wr /b 2; rm /a", "mv /b /a", "/a=2", ""],
        ["wr /b 2; wr /a 2", "wr /a 104", "mv /b /a", "/a=104", ""],
        [
            "wr /b 1; wr /c 3; wr /a 2",
            "wr /c 2; mv /b /a",
            "wr /b 5; mv /c /a",
            "/a=? ! /a:add/add",
            "",
        ],
        [
            "wr /b 1; wr /c 3; wr /a 2",
            "wr /c 2; mv /b /a",
            "wr /b 2; mv /c /a",
            "/a=2",
            "",
        ],
        [
            "wr /.lww /a; wr /b 1; wr /a 2",
            "wr /b 2; wr /a 104; ch /a 600",
            "mv /b /a; to /a",
            "/.lww=/a /a(600)=2 ~ /a:theirs",
            "/.lww=/a /a(600)=2 ~ /a:ours",
        ],
        [
            "mk /b; wr /b/b 101; wr /b/a 102 > rm /b/a; wr /b/a 104",
            "wr /b/b 102",
            "mv /b/b /zs; mv /b/a /b/b; mv /zs /b/a; ch /b/a 600",
            "/b/ /b/a(600)=? /b/b=104 ! /b/a:add/add",
            "",
        ],
    ]);
}

/// The same for a mode: ours' change of the file it has there is one, whatever it
/// changed in the file that theirs moved there.
#[test]
fn a_mode_changed_where_the_other_side_moved_a_file() {
    check_all(&[
        [
            "wr /b 1; wr /a 2; ch /a 600",
            "ch /b 600; ch /a 640",
            "mv /b /a",
            "/a(640)=1 ! /a:mode",
            "",
        ],
        [
            "wr /b 1; wr /a 2; ch /a 600",
            "ch /b 640; ch /a 640",
            "mv /b /a",
            "/a(640)=1",
            "",
        ],
        [
            "wr /b 1; wr /a 2; ch /a 600",
            "ch /b 600",
            "mv /b /a",
            "/a(600)=1",
            "",
        ],
        [
            "wr /b 1; wr /a 2; ch /a 600",
            "ch /a 640",
            "mv /b /a",
            "/a=1 ! /a:mode",
            "",
        ],
        [
            "wr /b 1; wr /a 2; ch /a 600",
            "ch /b 600; ch /a 640; wr /a 3",
            "mv /b /a",
            "/a(640)=? ! /a:content /a:mode",
            "",
        ],
        [
            "wr /b 1; wr /a 2",
            "ch /b 600; ch /a 640",
            "mv /b /a",
            "/a(600)=1 ! /a:mode",
            "",
        ],
    ]);
}

/// A side moved a file onto another and gave it the bytes the base has there. When
/// the other side deleted the file, that is a conflict still; the name is not
/// kept against its own deletion.
#[test]
fn a_file_with_the_bytes_of_the_one_it_replaced() {
    check_all(&[
        [
            "wr /c 2; wr /d 0",
            "mv /c /d; wr /d 0",
            "rm /c",
            "/d=? ! /d:modify/delete",
            "/d=? ! /d:delete/modify",
        ],
        [
            "wr /c 2; wr /d 0",
            "mv /c /d; wr /d 0",
            "rm /c; rm /d",
            "",
            "",
        ],
        [
            "wr /c 2; wr /d 0",
            "mv /c /d; wr /d 0",
            "rm /c; wr /d 5",
            "/d=5",
            "",
        ],
        [
            "wr /c 2; wr /d 0",
            "mv /c /d; wr /d 0; ch /d 600",
            "rm /c",
            "/d(600)=? ! /d:modify/delete",
            "/d(600)=? ! /d:delete/modify",
        ],
        [
            "mk /a; mk /a/b; wr /a/b/c 2; wr /a/b/d 1",
            "rm /a/b",
            "mv /a/b/d /a/b/c; wr /a/b/c 7",
            "/a/ /a/b/ /a/b/c=? ! /a/b/c:delete/modify",
            "/a/ /a/b/ /a/b/c=? ! /a/b/c:modify/delete",
        ],
        [
            "mk /a; mk /a/b; wr /a/b/c 2; wr /a/b/d 1",
            "rm /a/b",
            "mv /a/b/d /a/b/c; wr /a/b/c 2; wr /a/b/n 5",
            "/a/ /a/b/ /a/b/n=5",
            "",
        ],
        [
            "mk /a; mk /a/b; wr /a/b/c 2; wr /a/d 1",
            "rm /a/b",
            "mv /a/d /a/b/c; wr /a/b/c 2",
            "/a/ /a/b/ /a/b/c=2",
            "",
        ],
    ]);
}

/// Ours changed a file in the folder that theirs replaced by another one, with a
/// new file at that name: this one takes a mode, and the base's file in it does
/// not. An edit keeps its folder.
#[test]
fn a_file_in_a_folder_another_one_replaced() {
    check_all(&[
        [
            "mk /c; mk /a; mk /a/d; wr /c/b 3",
            "ch /c/b 600",
            "mv /a/d /z0; mv /z0 /c; wr /c/b 104",
            "/a/ /c/ /c/b(600)=104",
            "",
        ],
        [
            "mk /c; mk /a; mk /a/d; wr /c/b 3",
            "ch /c/b 600; wr /a/d/b 7",
            "mv /a/d /z0; mv /z0 /c; wr /c/b 104",
            "/a/ /c/ /c/b=? ! /a/d/b:add/add",
            "/a/ /c/ /c/b=? ! /c/b:add/add",
        ],
        [
            "mk /c; mk /a; mk /a/d; wr /c/b 3",
            "wr /c/b 102",
            "mv /a/d /z0; mv /z0 /c; wr /c/b 104",
            "/a/ /a/d/ /a/d/b=104 /c/ /c/b=? ! /c:type /c/b:modify/delete",
            "/a/ /a/d/ /a/d/b=104 /c/ /c/b=? ! /c:type /c/b:delete/modify",
        ],
        [
            "mk /c; mk /a; mk /a/d; wr /c/b 3; wr /a/d/b 9",
            "ch /c/b 600",
            "mv /a/d /z0; mv /z0 /c",
            "/a/ /c/ /c/b=9",
            "",
        ],
    ]);
}

/// At the path of a file that ours changed, theirs has a new one, in a folder that
/// ours holds elsewhere and has another entry in at that name. The change is not
/// one of that name: it stays with ours' file.
#[test]
fn a_changed_file_is_not_merged_into_a_folder_held_elsewhere() {
    check_all(&[
        [
            "mk /a; mk /a/b; wr /a/b/b 1",
            "mv /a/b/b /z1; mv /a/b /z2; mv /z2 /a; mk /a/b; mv /z1 /a/b/b; wr /a/b/b 3",
            "rm /a/b/b; wr /a/b/b 3",
            "/a/ /a/b/ /a/b/b=? ! /a/b:type /a/b/b:modify/delete",
            "/a/ /a/b=3 ! /a/b/b:type",
        ],
        [
            "mk /c; mk /c/b; mk /a; wr /a/a 3",
            "wr /a/a 102; mv /a/a /z0; mv /c/b /z1; mv /a /z3; mv /c /z4; mv /z4 /a; mv /z0 /a/a; mv /z3 /b; mv /z1 /b/a",
            "rm /c; rm /a/a; wr /a/a 3",
            "/a/ /a/a=? /b/ /b/a/ ! /a/a:modify/delete",
            "/a/ /a/a=? /b/ /b/a/ ! /a/a:delete/modify",
        ],
        [
            "mk /c; mk /c/b; mk /a; wr /a/a 3",
            "wr /a/a 102; mv /a/a /z0; mv /c/b /z1; mv /a /z3; mv /c /z4; mv /z4 /a; mv /z0 /a/a; mv /z3 /b; mv /z1 /b/a",
            "rm /c; rm /a/a; wr /a/a 7",
            "/a/ /a/a=? /b/ /b/a/ ! /a/a:modify/delete /b/a:type",
            "/a/ /a/a=? /b/ /b/a=7 ! /a/a:delete/modify /a/a:type",
        ],
        [
            "mk /a; mk /b; wr /b/a 102; mk /a/a",
            "rm /b/a; wr /b/a 104",
            "wr /b/a 105; mv /a/a /z0; mv /b/a /z1; mv /b /z4; mk /b; mv /z1 /b/a; mv /z4 /a; mv /z0 /a/a",
            "/a/ /a/a/ /b/ /b/a=104 ! /a:type /b:type /b/a:type",
            "/a/ /a/a/ /b/ /b/a=? ! /a/a:type /b/a:modify/delete",
        ],
    ]);
}

/// One of its names is decided for another file, and another name keeps the file:
/// it is there with its own bytes.
#[test]
fn a_linked_file_that_lost_a_name_is_kept_at_another() {
    check_all(&[
        [
            "wr /c 3; ln /c /a > mk /d",
            "wr /a 104",
            "mv /d /c; rm /a; wr /a 2",
            "/a=? /c=104 /d/ ! /a:content /c:type /d:type",
            "/a=? /d/ ! /a:content /c:type",
        ],
        [
            "wr /c 3; ln /c /a > mk /d",
            "wr /a 104",
            "mv /d /c; rm /a",
            "/a=?& /c=?& /d/ ! /a:modify/delete /c:type /d:type",
            "/a=?& /c=?& /d/ ! /a:delete/modify /c:type",
        ],
        [
            "wr /c 3; ln /c /a > mk /d",
            "wr /a 104",
            "mv /d /c; rm /a; sy /a t",
            "/a=104& /c=104& /d/ ! /a:type /c:type /d:type",
            "/a=t /d/ ! /a:type /c:type",
        ],
        [
            "wr /c 3; ln /c /a > mk /d",
            "wr /a 104",
            "rm /c; mk /c; rm /a; wr /a 2",
            "/a=? /c/ /d/ ! /a:content",
            "",
        ],
        [
            "wr /c 3; ln /c /a",
            "wr /a 104; mv /c /e",
            "rm /c; rm /a; wr /a 2",
            "/a=? /e=104 ! /a:content",
            "",
        ],
        [
            "wr /c 3; ln /c /a",
            "wr /a 104; mk /b; ln /c /b/e",
            "rm /c; rm /a; wr /a 2",
            "/a=? /b/ /b/e=104 ! /a:content",
            "",
        ],
    ]);
}

/// The bytes at the name are the base's, but the file is another one, which the
/// other side holds too.
#[test]
fn a_file_moved_onto_one_with_its_bytes_outlives_the_deletion_there() {
    check_all(&[
        [
            "mk /u; wr /u/f 1; mk /u/a; wr /u/a/x 1",
            "rm /u/a",
            "mv /u/f /u/a/x",
            "/u/ /u/a/ /u/a/x=1",
            "",
        ],
        [
            "mk /u; wr /u/f 1; mk /u/a; wr /u/a/x 1",
            "rm /u/a/x",
            "mv /u/f /u/a/x",
            "/u/ /u/a/ /u/a/x=1",
            "",
        ],
        [
            "mk /u; wr /u/f 1; mk /u/a; wr /u/a/x 2",
            "rm /u/a",
            "mv /u/f /u/a/x",
            "/u/ /u/a/ /u/a/x=? ! /u/a/x:delete/modify",
            "/u/ /u/a/ /u/a/x=? ! /u/a/x:modify/delete",
        ],
    ]);
}

/// The other side left the file there alone, changed it, or put it back into a
/// folder of its own.
#[test]
fn a_file_moved_onto_another_in_a_folder_made_again() {
    check_all(&[
        [
            "mk /a; wr /a/x 1; wr /f 8",
            "rm /a; mk /a; ch /f 700; mv /f /a/x",
            "rm /f; wr /a/n 3",
            "/a/ /a/n=3 /a/x(700)=8",
            "",
        ],
        [
            "mk /a; wr /a/x 1; wr /f 8",
            "rm /a; mk /a; ch /f 700; mv /f /a/x",
            "rm /f; wr /a/n 3; wr /a/x 2",
            "/a/ /a/n=3 /a/x(700)=? ! /a/x:content",
            "",
        ],
        [
            "mk /a; wr /a/c 5; wr /f 2",
            "mv /f /a/c; to /a/c",
            "rm /f; mv /a /t; mk /a; mv /t/c /a/c; rm /t",
            "/a/ /a/c=2",
            "",
        ],
        [
            "mk /a; wr /a/c 5; wr /f 2",
            "mv /f /a/c",
            "rm /f; mv /a /t; mk /a; mv /t/c /a/c; rm /t; to /a/c",
            "/a/ /a/c=2",
            "",
        ],
    ]);
}

#[test]
fn a_folder_moved_away_and_a_file_moved_onto_its_name() {
    check_all(&[
        [
            "mk /d; mk /d/a; wr /d/a/a 5",
            "rm /d/a; mk /d/a",
            "mv /d/a /d/d; mv /d/d/a /d/a; wr /d/a 57",
            "/d/ /d/a=? /d/d/ ! /d/a:delete/modify",
            "/d/ /d/a=? /d/d/ ! /d/a:modify/delete",
        ],
        [
            "mk /c; mk /b; wr /b/b 2",
            "rm /c; rm /b; mk /b",
            "mv /c /t; mv /b /c; mv /t /b; mv /c/b /b/b",
            "/b/ /b/b=2 /c/",
            "",
        ],
    ]);
}

/// Whichever side the merge walks: theirs where both changed it, as for one
/// folder.
#[test]
fn two_folders_that_become_one_have_the_mode_either_side_gave() {
    check_all(&[
        [
            "mk /a; wr /a/f 1",
            "rm /a; mk /a; wr /a/x 2; ch /a 700",
            "wr /a/y 3",
            "/a/(700) /a/x=2 /a/y=3",
            "",
        ],
        [
            "mk /a; wr /a/f 1",
            "rm /a; mk /a; wr /a/x 2",
            "rm /a; mk /a; wr /a/y 3; ch /a 600",
            "/a/(600) /a/x=2 /a/y=3",
            "",
        ],
        [
            "mk /a; wr /a/f 1",
            "rm /a; mk /a; ch /a 700",
            "rm /a; mk /a; ch /a 600",
            "/a/(600)",
            "/a/(700)",
        ],
        ["mk /a", "rm /a; mk /a", "ch /a 700", "/a/(700)", ""],
        [
            "mk /b; mk /c",
            "rm /b; ch /c 700",
            "rm /c; mv /b /c",
            "/c/(700)",
            "",
        ],
        ["mk /a", "rm /a", "ch /a 700", "", ""],
    ]);
}

/// A rule takes the newer change, which is theirs here, also where one side moved
/// the file or a folder above it: its time is read where that side holds it.
#[test]
fn a_rule_takes_the_newer_change_of_a_moved_file() {
    for [base, ours, theirs, result] in [
        [
            "wr /.lww f; mk /b; wr /b/f 1",
            "wr /b/f 2",
            "mv /b /a; wr /a/f 3",
            "/.lww=f /a/ /a/f=3",
        ],
        [
            "wr /.lww f; mk /b; wr /b/f 1",
            "mv /b /a; wr /a/f 2",
            "wr /b/f 3",
            "/.lww=f /a/ /a/f=3",
        ],
        [
            "wr /.lww *; wr /f 1",
            "wr /f 2",
            "mv /f /g; wr /g 3",
            "/.lww=* /g=3",
        ],
        [
            "wr /.lww *; wr /f 1",
            "mv /f /g; wr /g 2",
            "wr /f 3",
            "/.lww=* /g=3",
        ],
        [
            "wr /.lww f; mk /b; wr /b/f 1; mk /b/c; wr /b/c/n 1",
            "wr /b/c/n 2; rm /b/f",
            "mv /b /a; wr /a/f 3",
            "/.lww=f /a/ /a/c/ /a/c/n=2 /a/f=3",
        ],
    ] {
        let [b, o, t] = &trees([base, ours, theirs]);
        for (left, right, kept_ours) in [(o, t, false), (t, o, true)] {
            let name = format!("{base} | {ours} | {theirs}, kept ours: {kept_ours}");
            let (pool, outcomes) = merges(&name, [b, left, right]);
            for outcome in &outcomes {
                let shown = line(&pool, outcome);
                assert_eq!(shown.split(" ~ ").next(), Some(result), "{name}");
                let kept: Vec<bool> = outcome.lww.iter().map(|ruled| ruled.kept_ours).collect();
                assert_eq!(kept, [kept_ours], "{name}: {shown}");
            }
        }
    }
}

/// The publication lane holds back every other Commit of a Branch: what it reads
/// must not follow the files of a folder that ours alone made or added to, where
/// theirs has something else at its name or deleted it.
#[test]
fn the_lane_does_not_read_every_file_of_a_folder_ours_added_to() {
    let reads = |[base, ours, theirs]: [&str; 3], files: usize| {
        let [base, mut ours, theirs] = trees([base, ours, theirs]);
        for file in 0..files {
            ours.write(&format!("/big/f{file}"), "1\n");
        }
        let pool = Pool::default();
        let roots = roots(&pool, &base, &ours, &theirs);
        let hints = Hints::of(&[&base, &theirs]);
        let before = pool.1.get();
        lane(&pool, roots, &hints, WalkSide::Theirs).expect("lane");
        pool.1.get() - before
    };
    for steps in [
        ["wr /k 1", "mk /big", "wr /big 2"],
        ["wr /k 1", "mk /big", "mv /k /big"],
        ["mk /k; wr /k/a 1", "mk /big", "mv /k /big"],
        ["mk /big; wr /big/k 1", "to /big", "rm /big"],
        [
            "mk /big; wr /big/k 1; wr /k 1",
            "to /big",
            "rm /big; wr /k 2",
        ],
        ["wr /.lww /big; mk /k; wr /k/a 1", "mk /big", "mv /k /big"],
    ] {
        let [few, many] = [300, 6_000].map(|files| reads(steps, files));
        assert!(many <= few + 8, "{steps:?}: {few} reads, then {many}");
    }
}
