use layerfs_content::merge::{Rule, Rules};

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
