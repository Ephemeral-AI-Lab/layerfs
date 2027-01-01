use layerfs_content::merge::{Rule, Rules};
use std::collections::BTreeSet;

#[test]
fn recursive_directory_glob_includes_direct_children() {
    let rule = Rule::glob("test/**/*.test.js");
    for path in [
        "/test/cart.test.js",
        "/test/routes/cart-api.test.js",
        "/test/a/b/deep.test.js",
    ] {
        assert!(rule.matches_path(path), "{path}");
    }
    for path in [
        "/other/cart.test.js",
        "/test/routes/cart.js",
        "/test/prefixcart.test.jsx",
    ] {
        assert!(!rule.matches_path(path), "{path}");
    }
}

#[test]
fn recursive_directory_glob_requires_complete_directory_names() {
    let rule = Rule::glob("src/**/index.js");
    assert!(rule.matches_path("/src/index.js"));
    assert!(rule.matches_path("/src/web/index.js"));
    assert!(!rule.matches_path("/src/webindex.js"));
    assert!(Rule::glob("**/index.js").matches_path("/index.js"));
    assert!(Rule::glob("src/**/*.js").matches_path("/src/cart.js"));
    assert!(!Rule::glob("src/*.js").matches_path("/src/web/cart.js"));
}

#[test]
fn last_writer_rules_share_recursive_directory_semantics() {
    let rules =
        Rules::load(&mut |path| Ok((path == "/.lww").then(|| "dist/**/bundle.js\n".into())))
            .unwrap();
    assert!(rules.matching("/dist/bundle.js").is_some());
    assert!(rules.matching("/dist/web/bundle.js").is_some());
    assert!(rules.matching("/dist/webbundle.js").is_none());
}

#[test]
fn consecutive_recursive_directory_globs_include_zero_directories() {
    for pattern in ["src/**/**/index.js", "src/**/**/**/index.js"] {
        let rule = Rule::glob(pattern);
        for path in ["/src/index.js", "/src/web/index.js", "/src/web/ui/index.js"] {
            assert!(rule.matches_path(path), "{pattern}: {path}");
        }
        assert!(!rule.matches_path("/src/webindex.js"), "{pattern}");
    }
    assert!(Rule::glob("**/**/index.js").matches_path("/index.js"));
    let rules =
        Rules::load(&mut |path| Ok((path == "/.lww").then(|| "dist/**/**/bundle.js\n".into())))
            .unwrap();
    assert!(rules.matching("/dist/bundle.js").is_some());
    assert!(rules.matching("/dist/web/bundle.js").is_some());
    assert!(rules.matching("/dist/webbundle.js").is_none());
}

#[test]
fn repeated_shared_include_with_a_cycle_matches_literal_inlining() {
    let mut reads = Vec::new();
    let rules = Rules::load(&mut |path| {
        reads.push(path.to_owned());
        Ok(match path {
            "/.lww" => Some("%include left\n%include right\n"),
            "/left" => Some("*.txt\n%include shared\n!special.txt\n"),
            "/shared" => Some("%include left\nspecial.txt\n"),
            "/right" => Some("%include shared\n"),
            _ => panic!("unexpected rule file {path}"),
        }
        .map(str::to_owned))
    })
    .unwrap();
    let inlined = Rules::of(
        &[
            "*.txt",
            "special.txt",
            "!special.txt",
            "*.txt",
            "!special.txt",
            "special.txt",
        ]
        .map(str::to_owned),
    );
    assert_eq!(reads, ["/.lww", "/left", "/shared", "/right"]);
    for path in ["/special.txt", "/other.txt", "/other.md"] {
        assert_eq!(rules.matching(path), inlined.matching(path), "{path}");
    }
}

#[test]
fn an_admitted_include_can_win_after_the_rule_file_budget_is_full() {
    let mut root = String::from("%include choice\n");
    let missing: Vec<_> = (0..14).map(|n| format!("/missing-{n}")).collect();
    for path in &missing {
        root.push_str(&format!("%include {path}\n"));
    }
    root.push_str("!result.txt\n%include /choice\n%include beyond\n");
    let mut reads = Vec::new();
    let rules = Rules::load(&mut |path| {
        reads.push(path.to_owned());
        Ok(match path {
            "/.lww" => Some(root.clone()),
            "/choice" => Some("result.txt\n".into()),
            "/beyond" => panic!("the file budget was already full"),
            _ => None,
        })
    })
    .unwrap();
    let mut expected_reads = vec!["/.lww".to_owned(), "/choice".to_owned()];
    expected_reads.extend(missing);
    assert_eq!(reads, expected_reads);
    assert_eq!(
        rules
            .matching("/result.txt")
            .map(|rule| rule.pattern.as_str()),
        Some("result.txt")
    );
}

/// An include path drops empty and `.` names; a path with no name left or a
/// name no tree can hold is read nowhere and stays a rule. Names are checked
/// one by one, as a lookup does, so a deep path is still read.
#[test]
fn include_paths_are_normalized_and_unnamable_ones_are_rules() {
    let (name, long) = ("n".repeat(255), "n".repeat(256));
    let deep = vec!["d"; 300].join("/");
    let root = format!(
        "%include ./.gitignore\n%include dir/\n%include a//b\n%include ../x\n\
         %include a/../b\n%include .\n%include ///\n%include ././\n%include a\\b\n\
         %include ./.lww\n%include {name}\n%include {long}\n%include {deep}\n"
    );
    let mut reads = Vec::new();
    let rules = Rules::load(&mut |path| {
        reads.push(path.to_owned());
        Ok(match path {
            "/.lww" => Some(root.clone()),
            "/.gitignore" => Some("*.gen\n".to_owned()),
            _ => None,
        })
    })
    .unwrap();
    let expected = ["/.lww", "/.gitignore", "/dir", "/a/b"].map(str::to_owned);
    let expected = [&expected[..], &[format!("/{name}"), format!("/{deep}")]].concat();
    assert_eq!(reads, expected);
    let decides = |path| rules.matching(path).map(|rule| rule.pattern.as_str());
    assert_eq!(decides("/x.gen"), Some("*.gen"));
    assert_eq!(decides("/%include ."), Some("%include ."));
}

/// Spellings of one include path are one file: it is read once, and its
/// last occurrence decides, after a negation between the first two.
#[test]
fn include_spellings_of_one_path_are_one_file() {
    let mut reads = Vec::new();
    let rules = Rules::load(&mut |path| {
        reads.push(path.to_owned());
        Ok(match path {
            "/.lww" => {
                Some("%include foo\n%include ./foo\n!x.gen\n%include /foo/\n%include //foo\n")
            }
            "/foo" => Some("*.gen\n"),
            _ => None,
        }
        .map(str::to_owned))
    })
    .unwrap();
    assert_eq!(reads, ["/.lww", "/foo"]);
    assert_eq!(
        rules.matching("/x.gen").map(|rule| rule.pattern.as_str()),
        Some("*.gen")
    );
}

#[test]
fn nested_repeated_includes_keep_one_copy_of_each_source_rule() {
    let mut reads = 0;
    let rules = Rules::load(&mut |path| {
        reads += 1;
        let level = if path == "/.lww" {
            0
        } else {
            path.strip_prefix("/layer-")
                .unwrap()
                .parse::<u32>()
                .unwrap()
        };
        if level == 15 {
            Ok(Some("result.txt\n".into()))
        } else {
            let next = level + 1;
            Ok(Some(format!(
                "%include layer-{next}\n!result.txt\n%include layer-{next}\n"
            )))
        }
    })
    .unwrap();
    let mut expected = vec!["!result.txt".to_owned(); 15];
    expected.push("result.txt".to_owned());
    assert_eq!(reads, 16);
    assert_eq!(rules, Rules::of(&expected));
}

/// An independent reading of the rules-file syntax (lww.rs module docs):
/// the positions a pattern's tokens can end at, tried one way at a time.
#[derive(Clone, Copy, Debug)]
enum Piece {
    Char(char),
    One,
    Name,
    Any,
    Directories,
}

fn pieces(pattern: &str) -> (bool, bool, Vec<Piece>) {
    let negated = pattern.starts_with('!');
    let body = if negated { &pattern[1..] } else { pattern };
    let body = body.strip_suffix('/').unwrap_or(body);
    let anchored = body.contains('/');
    let body = body.strip_prefix('/').unwrap_or(body);
    let chars: Vec<char> = body.chars().collect();
    let mut out: Vec<Piece> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let piece = match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                i += 1;
                let boundary = matches!(
                    out.last(),
                    None | Some(Piece::Char('/') | Piece::Directories)
                );
                if boundary && chars.get(i + 1) == Some(&'/') {
                    i += 1;
                    Piece::Directories
                } else {
                    Piece::Any
                }
            }
            '*' => Piece::Name,
            '?' => Piece::One,
            other => Piece::Char(other),
        };
        out.push(piece);
        i += 1;
    }
    (negated, anchored, out)
}

fn ends(pieces: &[Piece], path: &[char], at: usize, out: &mut BTreeSet<usize>) {
    let Some((piece, rest)) = pieces.split_first() else {
        out.insert(at);
        return;
    };
    let n = path.len();
    match piece {
        Piece::Char(c) if at < n && path[at] == *c => ends(rest, path, at + 1, out),
        Piece::One if at < n && path[at] != '/' => ends(rest, path, at + 1, out),
        Piece::Char(_) | Piece::One => {}
        Piece::Name => {
            let mut q = at;
            loop {
                ends(rest, path, q, out);
                if q < n && path[q] != '/' {
                    q += 1;
                } else {
                    break;
                }
            }
        }
        Piece::Any => (at..=n).for_each(|q| ends(rest, path, q, out)),
        Piece::Directories => {
            ends(rest, path, at, out);
            for p in at..n {
                if path[p] == '/' {
                    ends(rest, path, p + 1, out);
                }
            }
        }
    }
}

/// Whether `pattern` (its negation ignored) matches `path`: a whole run of
/// names from the start (anchored) or after any `/`, ending at the end or,
/// unless `whole`, before a `/`.
fn reference(pattern: &str, path: &str, whole: bool) -> bool {
    let (_, anchored, pieces) = pieces(pattern);
    let path: Vec<char> = path.trim_start_matches('/').chars().collect();
    let mut starts = vec![0];
    if !anchored {
        starts.extend((0..path.len()).filter(|&i| path[i] == '/').map(|i| i + 1));
    }
    starts.into_iter().any(|start| {
        let mut out = BTreeSet::new();
        ends(&pieces, &path, start, &mut out);
        out.into_iter()
            .any(|end| end == path.len() || (!whole && path[end] == '/'))
    })
}

/// #273: the matcher, its state reused across rules and stopping once no
/// position is reachable, decides every pattern and path as the syntax
/// says, for a whole path (`matches_path`) and for a path or one of its
/// parents (`matching`, where a negated rule clears the match).
#[test]
fn the_matcher_agrees_with_the_syntax_on_written_and_generated_patterns() {
    let mut patterns: Vec<String> = [
        "a",
        "a.txt",
        "*.txt",
        "*",
        "?",
        "??",
        "a?c",
        "/a",
        "a/",
        "/a/",
        "a/b",
        "a/b/",
        "a/*",
        "a/*.txt",
        "*/b",
        "**",
        "**/",
        "/**",
        "**/b",
        "**/b/c",
        "a/**",
        "a/**/c",
        "a/**/**/c",
        "**/**/c",
        "a**c",
        "a*c",
        "*a*",
        "**a**",
        "***",
        "a/***/c",
        "src/**/*.rs",
        "!*.log",
        "!a/**",
        "dir/",
        "!dir/",
        "x?y/*",
        "*/",
        "a//b",
        "?/?",
        "a/?/c",
        "*.",
        ".*",
        "**.txt",
        "a/**.txt",
    ]
    .map(str::to_owned)
    .to_vec();
    let mut paths: Vec<String> = [
        "/a",
        "/a.txt",
        "/b.txt",
        "/abc",
        "/ac",
        "/a/b",
        "/a/b/c",
        "/a/x/c",
        "/a/x/y/c",
        "/a/c",
        "/b",
        "/b/c",
        "/x/b",
        "/x/b/c",
        "/x/a/b",
        "/src/m.rs",
        "/src/a/b/m.rs",
        "/src/m.rsx",
        "/x.log",
        "/d/x.log",
        "/dir",
        "/dir/f",
        "/x/dir/f",
        "/xay/q",
        "/a/b/",
        "/.hidden",
        "/a.",
        "/aXc/b",
        "/a/bc",
        "/c",
    ]
    .map(str::to_owned)
    .to_vec();
    // Generated over a small alphabet, so tokens meet in every order.
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = |bound: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % bound
    };
    let alphabet = ['a', 'b', '/', '*', '?', '.'];
    for _ in 0..1_500 {
        let mut pattern: String = if next(6) == 0 {
            "!".into()
        } else {
            String::new()
        };
        for _ in 0..1 + next(7) {
            pattern.push(alphabet[next(6) as usize]);
        }
        patterns.push(pattern);
    }
    for _ in 0..60 {
        let mut path = String::from("/");
        for _ in 0..1 + next(8) {
            path.push(['a', 'b', '/', '.'][next(4) as usize]);
        }
        paths.push(path);
    }
    let mut checked = 0;
    for pattern in &patterns {
        let negated = pattern.starts_with('!');
        let rule = Rule::glob(pattern);
        let rules = Rules::of(std::slice::from_ref(pattern));
        for path in &paths {
            assert_eq!(
                rule.matches_path(path),
                reference(pattern, path, true),
                "{pattern:?} whole {path:?}"
            );
            assert_eq!(
                rules.matching(path).is_some(),
                !negated && reference(pattern, path, false),
                "{pattern:?} {path:?}"
            );
            checked += 1;
        }
    }
    assert!(checked > 100_000, "{checked}");
}

#[test]
fn glob_uses_component_boundaries_on_deep_and_noncanonical_paths() {
    let deep = format!("/{}", "répertoire/".repeat(128));
    let deep_paths = [
        format!("{deep}LICENSE"),
        format!("{deep}missing"),
        format!("{deep}LICENSE/extra"),
        format!("{deep}LICENSE//"),
    ];
    for pattern in [
        "LICENSE",
        "LICEN??",
        "/LICENSE",
        "**LICENSE",
        "ré*/**/LICENSE",
    ] {
        let pattern = pattern.to_owned();
        let rule = Rule::glob(&pattern);
        let rules = Rules::of(std::slice::from_ref(&pattern));
        for path in &deep_paths {
            assert_eq!(rule.matches_path(path), reference(&pattern, path, true));
            assert_eq!(
                rules.matching(path).is_some(),
                reference(&pattern, path, false)
            );
        }
    }

    for pattern in ["", "/", "*", "?", "é", "a**", "**name", "a/**/name"] {
        let pattern = pattern.to_owned();
        let rule = Rule::glob(&pattern);
        let rules = Rules::of(std::slice::from_ref(&pattern));
        for path in ["", "/", "///", "a//name/", "//a/é", "/a//é/", "/a/é\n"] {
            assert_eq!(rule.matches_path(path), reference(&pattern, path, true));
            assert_eq!(
                rules.matching(path).is_some(),
                reference(&pattern, path, false)
            );
        }
    }

    let long = "é".repeat(1024);
    assert!(Rule::glob("***é*").matches_path(&format!("/a/{long}/é")));
    assert!(!Rule::glob("***x*").matches_path(&format!("/a/{long}/é")));

    let rules = Rules::of(&["LICENSE".into(), "!LICENSE/extra".into()]);
    assert_eq!(
        rules.matching("/d/LICENSE/extra").unwrap().pattern,
        "LICENSE"
    );
    assert!(rules.matching("/LICENSE/extra/child").is_none());
}

/// #273: a load keeps only rule and include lines of each file. Comments,
/// blank and indented lines, an include written inside a comment and a
/// comment-heavy include leave the reads and the rules as literal inlining
/// of the rule lines gives them.
#[test]
fn comments_and_blank_lines_leave_reads_and_rules_unchanged() {
    let mut heavy = String::new();
    for n in 0..20_000 {
        heavy.push_str(&format!("# comment {n} %include never\n\n"));
    }
    heavy.push_str("  !keep.txt  \n# last\n%include tail\n   \n*.tmp\n");
    let mut reads = Vec::new();
    let rules = Rules::load(&mut |path| {
        reads.push(path.to_owned());
        Ok(match path {
            "/.lww" => Some(
                "# head\n\n   *.txt\n# %include never\n%include heavy\n  # x\nlast.txt\n"
                    .to_owned(),
            ),
            "/heavy" => Some(heavy.clone()),
            "/tail" => Some("\n\n# only\nkeep.txt\n\n".to_owned()),
            _ => panic!("unexpected rule file {path}"),
        })
    })
    .unwrap();
    assert_eq!(reads, ["/.lww", "/heavy", "/tail"]);
    let inlined =
        Rules::of(&["*.txt", "!keep.txt", "keep.txt", "*.tmp", "last.txt"].map(str::to_owned));
    assert_eq!(rules, inlined);
}

/// #1149: a `#` after whitespace is part of a gitignore pattern; the rules
/// name such patterns so a merge can say so, and a whole-line comment or a
/// `#` inside a name is no such pattern.
#[test]
fn rules_name_the_patterns_that_hold_a_trailing_comment() {
    let rules = Rules::load(&mut |path| {
        Ok((path == "/.lww").then(|| {
            "# a whole-line comment\n*.json # take newer\nissue#12/*\ndist/\t#x\n*.lock\n".into()
        }))
    })
    .unwrap();
    assert_eq!(
        rules.trailing_comments(),
        ["*.json # take newer", "dist/\t#x"]
    );
    assert!(
        rules.matching("/a.json").is_none(),
        "the note is part of the pattern"
    );
    assert!(rules.matching("/issue#12/a").is_some());
    assert!(Rules::of(&["*.json".into()]).trailing_comments().is_empty());
}
