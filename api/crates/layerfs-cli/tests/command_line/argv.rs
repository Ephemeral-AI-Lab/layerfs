//! A command-line word that is not UTF-8 is a wrong command line (exit 2,
//! nothing called). Unix accepts arbitrary bytes, Windows unpaired surrogates.
use crate::common;
use common::{layerfs, run, tempdir, text};
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;

#[cfg(unix)]
fn bad() -> OsString {
    OsString::from_vec(vec![b'a', 0xff, 0xfe])
}

#[cfg(windows)]
fn bad() -> OsString {
    use std::os::windows::ffi::OsStringExt;
    OsString::from_wide(&[u16::from(b'a'), 0xd800])
}

#[test]
fn a_word_that_is_not_utf8_is_exit_2_wherever_it_stands() {
    let home = tempdir("argv");
    let positions: [Vec<OsString>; 5] = [
        vec![bad()],
        vec!["store".into(), "get".into(), bad()],
        vec!["store".into(), "get".into(), "--".into(), bad()],
        vec!["file".into(), "write".into(), "--message".into(), bad()],
        vec!["help".into(), bad()],
    ];
    for words in positions {
        let out = run(&mut layerfs(&home, &words));
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(out.status.code(), Some(2), "{words:?}: {stderr}");
        assert!(stdout.is_empty(), "{words:?}: {stdout}");
        assert!(!stderr.contains("panicked"), "{words:?}: {stderr}");
        assert!(stderr.contains("not valid UTF-8"), "{words:?}: {stderr}");
        #[cfg(unix)]
        assert!(stderr.contains(r"a\xFF\xFE"), "names the word: {stderr}");
        #[cfg(windows)]
        assert!(
            stderr.contains(&format!("{:?}", bad())),
            "names the word: {stderr}"
        );
    }
    assert!(!home.join("store").exists(), "nothing was called");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_word_in_another_script_is_still_passed_on_whole() {
    let home = tempdir("argv-utf8");
    #[cfg(unix)]
    let words = ["store", "get", "商店"];
    #[cfg(windows)]
    let words = ["branch", "fork", "商店/web", "work"];
    let out = run(&mut layerfs(&home, &words));
    assert_eq!(out.status.code(), Some(125), "a refusal, not a usage error");
    assert!(text(&out.stderr).contains("商店"), "{:?}", out.stderr);
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[test]
fn workspace_unmount_is_always_destructive_and_rejects_old_flags() {
    check_unmount_help_and_flags();
}

#[cfg(windows)]
#[test]
fn workspace_unmount_requires_explicit_unc_closure_and_rejects_old_flags() {
    check_unmount_help_and_flags();
}

fn check_unmount_help_and_flags() {
    let home = tempdir("unmount-argv");
    let help = run(&mut layerfs(&home, &["workspace", "unmount", "--help"]));
    assert!(help.status.success());
    let out = text(&help.stdout);
    #[cfg(unix)]
    assert!(out.contains("permanently destroy"), "{out}");
    #[cfg(windows)]
    {
        assert!(out.contains("--confirm-unc-closed"), "{out}");
        assert!(out.contains("--controller-stdin"), "{out}");
    }
    for flag in ["--force", "--discard"] {
        assert!(!out.contains(flag), "{out}");
        let args = ["workspace", "unmount", "box:work", flag];
        let result = run(&mut layerfs(&home, &args));
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        assert!(text(&result.stderr).contains(flag));
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
/// A command line the table can judge is judged here, before any call:
/// a `--with` section the call does not take is exit 2; help shows a
/// Commit message as `-m`; each accepted option is listed once.
#[test]
fn the_parser_and_help_follow_the_table() {
    let parse = |name: &str, line: &[&str]| {
        let call = layerfs_api::find(name).expect(name);
        let words: Vec<String> = line.iter().map(|w| (*w).to_owned()).collect();
        layerfs_cli::parse::parse(call, &words, &mut &b""[..])
    };
    let refused = parse("commit.diff", &["shop/api", "agent", "--with", "live"])
        .err()
        .unwrap()
        .0;
    assert_eq!(
        refused,
        "commit.diff: --with names `live`; this call takes patch"
    );
    let refused = parse("branch.list", &["shop/api", "--with", "patch"])
        .err()
        .unwrap()
        .0;
    assert!(refused.ends_with("this call takes no section"), "{refused}");
    assert!(parse("commit.diff", &["shop/api", "agent", "--with", "patch"]).is_ok());
    let refused = parse("workspace.exec", &["sb:w", "true", "--events"])
        .err()
        .unwrap()
        .0;
    assert_eq!(refused.matches("--progress").count(), 1, "{refused}");
    assert!(!refused.contains("--stream"), "{refused}");
    let commit = layerfs_api::find("workspace.commit").unwrap();
    let usage = layerfs_cli::help::usage(commit);
    assert!(usage.contains(" [-m msg] "), "{usage}");
    // the whole run: exit 2 and nothing called
    let home = tempdir("argv-with");
    let out = run(&mut layerfs(
        &home,
        &["commit", "diff", "shop/api", "agent", "--with", "live"],
    ));
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(!home.join("store").exists(), "nothing was called");
    let _ = std::fs::remove_dir_all(home);
}

#[cfg(windows)]
#[test]
fn native_parser_and_help_offer_private_stdin_and_reject_inline_authority() {
    let call = layerfs_api::find("workspace.commit").unwrap();
    let usage = layerfs_cli::help::usage(call);
    assert!(usage.contains("[-m msg]"), "{usage}");
    assert!(usage.contains("--controller-stdin"), "{usage}");
    assert!(usage.contains("--flush-files-stdin"), "{usage}");
    let words = ["test", "--controller", "private"].map(str::to_owned);
    let refused = layerfs_cli::parse::parse(call, &words, &mut &b""[..])
        .err()
        .unwrap()
        .0;
    assert!(refused.contains("--controller"), "{refused}");
    assert!(!refused.contains("private"), "{refused}");
}
