#![cfg(windows)]
use layerfs_windows::smb::{relative, Options};
#[test]
fn roles_require_distinct_account_sids() {
    let mut opts = Options {
        fold: false,
        reader: "-".into(),
        writer: "-".into(),
    };
    opts.check().unwrap();
    for account in [
        "S-1-1-0",
        "S-1-5-32-544",
        "S-1-5-21-1-2-3",
        "S-1-5-21-1-2-3-4294967296",
        "S-1-5-21-1-2-3-4\n",
    ] {
        opts.reader = account.into();
        assert!(opts.check().is_err(), "{account:?}");
    }
    opts.reader = "S-1-5-21-1-2-3-1000".into();
    opts.writer.clone_from(&opts.reader);
    assert!(opts.check().is_err());
    opts.writer = "S-1-5-21-1-2-3-1001".into();
    opts.check().unwrap();
}

#[test]
fn paths_stay_relative_to_the_workspace() {
    for p in [
        r"c:target",
        r"\\host\share",
        r"\abs",
        "a/b/..",
        "..\\file",
        "a//b",
        "x.",
        "x ",
        "file:stream",
        "a\0b",
    ] {
        assert!(relative(p).is_err(), "{p:?}");
    }
    assert_eq!(
        relative(r"src\file name.cpp").unwrap(),
        r"src\file name.cpp"
    );
}
