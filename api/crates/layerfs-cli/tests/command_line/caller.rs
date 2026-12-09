//! Every call names who makes it (#1104): `--caller`, else `LAYERFS_CALLER`;
//! a call with neither, or with a caller that is empty, too long or holds a
//! control character, is refused `InvalidInput` before it has any effect.
//! `cargo test` gives every test a caller (`.cargo/config.toml`), so these
//! remove it from the child's environment to see the refusal.
use crate::common;
use common::{layerfs, run, tempdir, text};
use std::path::Path;

/// `words` on `home` with no `LAYERFS_CALLER`: (exit code, stdout, stderr).
fn without_env(home: &Path, words: &[&str]) -> (Option<i32>, String, String) {
    let out = run(layerfs(home, words).env_remove("LAYERFS_CALLER"));
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

#[test]
fn a_call_without_a_caller_is_refused_and_makes_nothing() {
    let home = tempdir("no-caller");
    let (code, out, err) = without_env(&home, &["store", "create", "shop"]);
    assert_eq!(code, Some(125), "{out}{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.starts_with(r#"{"error":"InvalidInput","#), "{err}");
    assert!(
        err.contains("every call needs a caller: pass --caller <name> or set LAYERFS_CALLER"),
        "{err}"
    );
    // nothing was made: the Store is not there
    let (code, _, err) = without_env(&home, &["store", "get", "shop", "--caller", "a"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(err.contains("no Store named shop"), "{err}");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn the_option_or_the_environment_names_the_caller() {
    let home = tempdir("caller-given");
    let (code, out, err) = without_env(&home, &["store", "create", "shop", "--caller", "agent-a"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let out = run(layerfs(&home, &["store", "get", "shop"])
        .env_remove("LAYERFS_CALLER")
        .env("LAYERFS_CALLER", "agent-b"));
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn the_old_option_and_environment_name_are_not_read() {
    let home = tempdir("caller-old-names");
    // LAYERFS_AUTHOR alone is not a caller.
    let out = run(layerfs(&home, &["store", "list"])
        .env_remove("LAYERFS_CALLER")
        .env("LAYERFS_AUTHOR", "agent-a"));
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("every call needs a caller: pass --caller <name> or set LAYERFS_CALLER"),
        "{err}"
    );
    // --author is a wrong command line, not an alias.
    let (code, out, err) = without_env(&home, &["store", "list", "--author", "agent-a"]);
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("unknown option --author"), "{err}");
    assert!(err.contains("--caller"), "{err}");
    assert!(!err.contains("accepted options: --author"), "{err}");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn an_empty_long_or_control_character_caller_is_refused() {
    let home = tempdir("caller-bad");
    let long = "a".repeat(256);
    for bad in ["", long.as_str(), "a\tb"] {
        let (code, _, err) = without_env(&home, &["store", "create", "shop", "--caller", bad]);
        assert_eq!(code, Some(125), "{bad:?}: {err}");
        assert!(
            err.starts_with(r#"{"error":"InvalidInput","#),
            "{bad:?}: {err}"
        );
        assert!(
            err.contains("`caller` must be 1 to 255 bytes with no control character"),
            "{bad:?}: {err}"
        );
    }
    let (code, _, err) = without_env(&home, &["store", "get", "shop", "--caller", "a"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(err.contains("no Store named shop"), "{err}");
    let _ = std::fs::remove_dir_all(home);
}
