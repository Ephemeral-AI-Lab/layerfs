//! `file glob`'s extra patterns and last folder, and `file grep`'s `-i`
//! and `-n`, as the shell reads them and its help says them.
use layerfs_api::Call;
use layerfs_protocol::sdk::SdkValue;

fn call(name: &str) -> &'static Call {
    layerfs_api::find(name).expect("in the table")
}

fn parse(name: &str, words: &[&str]) -> SdkValue {
    let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    match layerfs_cli::parse::parse(call(name), &words, &mut std::io::empty()) {
        Ok(parsed) => parsed.args,
        Err(why) => panic!("{words:?}: {}", why.0),
    }
}

fn texts(value: Option<&SdkValue>) -> Vec<&str> {
    match value {
        Some(SdkValue::List(items)) => (items.iter())
            .filter_map(|item| match item {
                SdkValue::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn glob_reads_more_patterns_and_takes_the_folder_last() {
    let one = parse("file.glob", &["s/p", "dev", "*.md"]);
    assert_eq!(one.get_text("pattern"), Some("*.md"));
    assert!(one.get("patterns").is_none() && one.get("path").is_none());
    let folder = parse("file.glob", &["s/p", "dev", "**/*.ts", "/src"]);
    assert_eq!(folder.get_text("path"), Some("/src"));
    assert!(folder.get("patterns").is_none());
    let several = parse("file.glob", &["s/p", "dev", "*.md", "*.txt", "/a/*.rs"]);
    assert_eq!(several.get_text("pattern"), Some("*.md"));
    assert_eq!(texts(several.get("patterns")), ["*.txt", "/a/*.rs"]);
    assert!(several.get("path").is_none());
    let both = parse("file.glob", &["s/p", "dev", "*.md", "README", "/docs"]);
    assert_eq!(texts(both.get("patterns")), ["README"]);
    assert_eq!(both.get_text("path"), Some("/docs"));
    // only the last word may be the folder
    let middle = parse("file.glob", &["s/p", "dev", "*.md", "/docs", "*.txt"]);
    assert_eq!(texts(middle.get("patterns")), ["/docs", "*.txt"]);
    assert!(middle.get("path").is_none());
    let help = layerfs_cli::help::call_help(call("file.glob"));
    assert!(
        help.contains("layerfs file glob <project> <branch> <pattern> [pattern ...] [path]"),
        "{help}"
    );
    assert!(help.contains("one with a / is matched from /"), "{help}");
}

#[test]
fn grep_reads_i_as_ignore_case_and_n_as_nothing() {
    let folded = parse("file.grep", &["s/p", "dev", "foo", "-i"]);
    assert_eq!(folded.get("ignore_case"), Some(&SdkValue::Bool(true)));
    let numbered = parse("file.grep", &["s/p", "dev", "foo", "-n", "/a"]);
    assert!(numbered.get("ignore_case").is_none());
    assert_eq!(numbered.get_text("path"), Some("/a"));
    assert!(!format!("{numbered:?}").contains("-n"), "{numbered:?}");
    // `-n` belongs to grep: another call refuses it
    let words = [
        "s/p".to_owned(),
        "dev".to_owned(),
        "*".to_owned(),
        "-n".to_owned(),
    ];
    assert!(layerfs_cli::parse::parse(call("file.glob"), &words, &mut std::io::empty()).is_err());
    let help = layerfs_cli::help::call_help(call("file.grep"));
    assert!(help.contains("[-i]"), "{help}");
    assert!(help.contains("also --ignore-case"), "{help}");
    assert!(
        help.contains("every match answers its line number"),
        "{help}"
    );
}
