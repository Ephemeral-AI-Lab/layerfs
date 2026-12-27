//! A unit can own a name independently of its parent or other links.

use super::*;

#[test]
fn parent_does_not_own_an_earlier_units_child() {
    let fixture = seeded("unit-parent-split");
    let inner = "/pkg/inner";
    sides(
        &fixture,
        ("l", vec![write(inner, "left")]),
        ("r", vec![write(inner, "right"), write("/pkg/drop", "lost")]),
    );
    fixture.apply(
        "l",
        vec![
            SdkValue::map([
                ("op", text("chmod")),
                ("path", text("/pkg")),
                ("mode", SdkValue::Int(0o700)),
            ]),
            write("/pkg/outer", "kept"),
        ],
    );
    let reply = merge(&fixture, "split", Some(bare(&[inner, "/pkg"]))).unwrap();
    assert_eq!(units_of(&reply)[0].get_text("kept"), Some("theirs"));
    assert_eq!(units_of(&reply)[1].get_text("kept"), Some("ours"));
    assert_eq!(read(&fixture, "split", inner).as_deref(), Some("right"));
    assert_eq!(
        read(&fixture, "split", "/pkg/outer").as_deref(),
        Some("kept")
    );
    let tree = view(&fixture, reply.get_text("root").unwrap());
    assert_eq!(under(&tree, "/pkg").len(), 3);
    assert!(tree
        .iter()
        .any(|l| l.starts_with("/pkg ") && l.ends_with(" mode=700")));
    let whole = merge(&fixture, "whole", Some(bare(&["/pkg", inner]))).unwrap();
    assert_eq!(units_of(&whole).len(), 1);
    assert_eq!(read(&fixture, "whole", inner).as_deref(), Some("left"));
    fixture.cleanup();
}

#[test]
fn required_children_cannot_replace_a_file_and_shared_values_must_agree() {
    for blocked in [true, false] {
        let f = seeded(if blocked { "unit-prefix" } else { "unit-link" });
        let (a, b) = if blocked {
            ("/top.txt", "/top.txt/new")
        } else {
            ("/nm/hl", "/out/hl")
        };
        let mut changes = vec![write(b, "b"), write("/marker", "early")];
        if blocked {
            changes.insert(0, rm(a));
        }
        sides(
            &f,
            ("l", vec![write(a, "a"), write("/.lww", "*\n")]),
            ("r", changes),
        );
        f.apply("l", vec![write("/marker", "late")]);

        f.apply("l", vec![write("/peer", "early")]);
        f.apply("r", vec![write("/peer", "latest")]);
        let groups = SdkValue::List(vec![
            group("child", &[b, "/peer"]),
            group("outer", &[a, "/marker"]),
        ]);
        let err = merge(&f, "m", Some(groups)).unwrap_err();
        assert_eq!(err.code, "Conflict");
        assert_eq!(int(&err.detail, "total"), 1);
        let Some(SdkValue::List(conflicts)) = err.detail.get("conflicts") else {
            panic!("{err:?}")
        };
        assert_eq!(
            conflicts[0].get_text("kind"),
            Some(if blocked { "type" } else { "content" })
        );
        f.fork("m");
        f.cleanup();
    }
}

#[test]
fn a_move_carries_an_ordinary_addition_but_cannot_create_a_forbidden_path() {
    let f = seeded("unit-carry");
    sides(
        &f,
        ("l", vec![mv("/src", "/dst"), write("/mark", "early")]),
        ("r", vec![write("/src/new", "data"), write("/mark", "late")]),
    );
    merge(&f, "ok", Some(bare(&["/mark"]))).unwrap();
    assert_eq!(read(&f, "ok", "/dst/new").as_deref(), Some("data"));
    assert_eq!(read(&f, "ok", "/src/new"), None);
    let groups = SdkValue::List(vec![group("include", &["/mark", "/dst/new"])]);
    let err = merge(&f, "refused", Some(groups)).unwrap_err();
    assert_eq!(err.code, "Conflict");
    f.fork("refused");
    f.cleanup();
}

#[test]
fn ordinary_directory_moves_can_compose_into_a_new_path() {
    let f = seeded("unit-compose");
    sides(
        &f,
        ("l", vec![mv("/nm", "/new"), write("/mark", "early")]),
        (
            "r",
            vec![mv("/nm/lib", "/nm/renamed"), write("/mark", "late")],
        ),
    );
    merge(&f, "ok", Some(bare(&["/mark"]))).unwrap();
    assert_eq!(read(&f, "ok", "/new/renamed/x").as_deref(), Some("x\n"));
    let groups = SdkValue::List(vec![group("include", &["/mark", "/new/renamed/x"])]);
    let err = merge(&f, "refused", Some(groups)).unwrap_err();
    assert_eq!(err.code, "Conflict");
    f.fork("refused");
    f.cleanup();
}

// A moved inode still has the old edit as an input unless that name
// itself was decided. A decision at the new path cannot silently erase it.
#[test]
fn a_move_does_not_change_which_edits_a_unit_can_discard() {
    let f = seeded("selection-scope");
    sides(
        &f,
        ("r", vec![write("/src/t", "edit"), write("/mark", "early")]),
        ("l", vec![mv("/src", "/dst"), write("/mark", "late")]),
    );
    for (name, paths) in [
        ("old", vec!["/src/t", "/mark"]),
        ("both", vec!["/src/t", "/dst/t", "/mark"]),
    ] {
        let rules = SdkValue::List(vec![group("protect", &paths)]);
        merge(&f, name, Some(rules)).unwrap();
        assert_eq!(read(&f, name, "/dst/t").as_deref(), Some("t\n"));
    }
    let new = SdkValue::List(vec![group("protect", &["/dst/t", "/mark"])]);
    assert_eq!(merge(&f, "new", Some(new)).unwrap_err().code, "Conflict");
    f.fork("new");
    f.cleanup();
}

#[test]
fn ambiguous_directory_inheritance_does_not_publish() {
    let f = seeded("selection-identity");
    sides(
        &f,
        (
            "l",
            vec![
                mv("/src", "/one"),
                write("/one/l", "left"),
                write("/m2", "early"),
            ],
        ),
        (
            "r",
            vec![
                mv("/src", "/two"),
                write("/two/r", "right"),
                write("/m1", "early"),
            ],
        ),
    );
    f.apply("l", vec![write("/m2", "late")]);
    f.apply("r", vec![write("/m1", "latest")]);
    let rules = SdkValue::List(vec![
        text("/one/l"),
        text("/two/r"),
        group("one", &["/one", "/m1"]),
        group("two", &["/two", "/m2"]),
    ]);
    let err = merge(&f, "m", Some(rules)).unwrap_err();
    assert_eq!(err.code, "Conflict");
    f.fork("m");
    f.cleanup();
}

// Reproduce both common parent moves and permutations. The winner of
// each group is set by a marker, independent of the directory listing.
#[test]
fn an_extra_sibling_cannot_change_the_selected_leaf() {
    let mut seed = 1590_u32;
    for n in 1..=4 {
        let f = Fixture::new(&format!("unit-random-{n}"), |root| {
            for i in 0..n {
                fs::create_dir(root.join(format!("d{i}"))).unwrap();
                fs::write(root.join(format!("d{i}/f")), format!("base{i}")).unwrap();
            }
            n * 2
        });
        let mut order: Vec<_> = (0..n).collect();
        for k in (1..n).rev() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            order.swap(k, seed as usize % k);
        }
        let dest = |i| {
            if n == 1 {
                "/new".to_string()
            } else {
                format!("/d{i}")
            }
        };
        let mut groups = Vec::new();
        for side in ["l", "r"] {
            f.fork(side);
            let mut ops: Vec<_> = (0..n)
                .map(|i| mv(&format!("/d{i}"), &format!("/hold{i}")))
                .collect();
            for (i, &to) in order.iter().enumerate() {
                ops.push(mv(&format!("/hold{i}"), &dest(to)));
                if n > 1 || side == "r" {
                    ops.push(write(&format!("{}/f", dest(to)), side));
                }
                ops.push(write(&format!("/m{i}"), side));
            }
            if side == "l" {
                ops.push(write(&format!("{}/extra", dest(0)), "new"));
            }
            f.apply(side, ops);
        }
        for i in 0..n {
            let marker = format!("/m{i}");
            f.apply(
                if i % 2 == 0 { "l" } else { "r" },
                vec![write(&marker, "late")],
            );
            groups.push(group(&marker, &[&format!("{}/f", dest(i)), &marker]));
        }
        merge(&f, "merged", Some(SdkValue::List(groups))).unwrap();
        for i in 0..n {
            let expected = if n == 1 {
                "base0"
            } else if i % 2 == 0 {
                "l"
            } else {
                "r"
            };
            assert_eq!(
                read(&f, "merged", &format!("{}/f", dest(i))).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(
            read(&f, "merged", &format!("{}/extra", dest(0))).as_deref(),
            Some("new")
        );
        f.cleanup();
    }
}
