//! Every call names who makes it (#1104): `--author`, else `LAYERFS_AUTHOR`;
//! a call with neither, or with an author that is empty, too long or holds a
//! control character, is refused `InvalidInput` before it has any effect.
//! `cargo test` gives every test an author (`.cargo/config.toml`), so these
//! remove it from the child's environment to see the refusal.
use crate::common;
use common::{layerfs, run, tempdir, text};
use std::path::Path;

/// `words` on `home` with no `LAYERFS_AUTHOR`: (exit code, stdout, stderr).
fn without_env(home: &Path, words: &[&str]) -> (Option<i32>, String, String) {
    let out = run(layerfs(home, words).env_remove("LAYERFS_AUTHOR"));
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

#[test]
fn a_call_without_an_author_is_refused_and_makes_nothing() {
    let home = tempdir("no-author");
    let (code, out, err) = without_env(&home, &["store", "create", "shop"]);
    assert_eq!(code, Some(125), "{out}{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.starts_with(r#"{"error":"InvalidInput","#), "{err}");
    assert!(err.contains("every call needs an author"), "{err}");
    // nothing was made: the Store is not there
    let (code, _, err) = without_env(&home, &["store", "get", "shop", "--author", "a"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(err.contains("no Store named shop"), "{err}");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn the_option_or_the_environment_names_the_author() {
    let home = tempdir("author-given");
    let (code, out, err) = without_env(&home, &["store", "create", "shop", "--author", "agent-a"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let out = run(layerfs(&home, &["store", "get", "shop"]).env("LAYERFS_AUTHOR", "agent-b"));
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn an_empty_long_or_control_character_author_is_refused() {
    let home = tempdir("author-bad");
    let long = "a".repeat(256);
    for bad in ["", long.as_str(), "a\tb"] {
        let (code, _, err) = without_env(&home, &["store", "create", "shop", "--author", bad]);
        assert_eq!(code, Some(125), "{bad:?}: {err}");
        assert!(
            err.starts_with(r#"{"error":"InvalidInput","#),
            "{bad:?}: {err}"
        );
    }
    let (code, _, err) = without_env(&home, &["store", "get", "shop", "--author", "a"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(err.contains("no Store named shop"), "{err}");
    let _ = std::fs::remove_dir_all(home);
}
