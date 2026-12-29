#![cfg(windows)]
use layerfs_os::windows_rename::validate;
use std::io::ErrorKind;

#[test]
fn exactly_one_relative_source_and_one_new_leaf() {
    for (from, name) in [
        ("one", "two"),
        ("dir/child", "new name.txt"),
        ("folder/subdir/file", "renamed"),
        ("dir/.nfs-not-a-reserved-name", "._ordinary"),
    ] {
        validate(from, name).unwrap();
    }
    validate("a", &"x".repeat(255)).unwrap();
    for name in [
        "",
        ".",
        "..",
        "../sibling",
        "subdir/sibling",
        r"subdir\sibling",
        r"\\server\share",
        r"C:\a",
        "x:stream",
        "trailing.",
        "ending ",
        "con",
        "com1",
        "NUL.doc",
        "aux .txt",
        "PRN",
        "LPT1.dat",
        "CONOUT$",
        "a*b",
        "a?b",
        "a|b",
        "a<b",
        "a>b",
        "e\"f",
        "embedded\0name",
        "control\nname",
        "old",
        "OLD",
        ".nfs000000000000000000000000",
        ".nfs.00000000.0000",
    ] {
        assert_eq!(
            validate("parent/old", name).unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "{name:?}"
        );
    }
    assert_eq!(
        validate("a", &"x".repeat(256)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}
#[test]
fn reject_redirects_and_encoding_loss_before_an_open() {
    for from in [
        "",
        "/a",
        "folder/",
        "folder//x",
        "folder/../x",
        "./old",
        r"x\old",
        r"\\?\D:\one",
        "folder:alt/file",
        "dir./fn",
        "folder/aux",
        "dir /name",
        "x/.nfs0123456789abcdeffedcba98",
    ] {
        assert_eq!(
            validate(from, "new").unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "{from:?}"
        );
    }
    for (from, name) in [("old", "归档"), ("résumé", "new"), ("old", "💬.txt")] {
        assert_eq!(
            validate(from, name).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
}

#[test]
fn an_unlisted_share_on_the_unc_loopback_range_is_required_before_open() {
    use layerfs_os::windows_rename::Source;
    use std::net::Ipv4Addr;
    let share = "a".repeat(32);
    for host in [
        [10, 0, 1, 1],
        [127, 0, 0, 1],
        [127, 0, 1, 0],
        [127, 0, 255, 1],
        [127, 0, 1, 255],
    ] {
        assert!(
            matches!(Source::open(Ipv4Addr::from(host),&share,"x","y"),Err(e)if e.kind()==ErrorKind::InvalidInput)
        );
    }
    for bad in [
        "..",
        "private/dir",
        &"A".repeat(32),
        &"a".repeat(31),
        "layerfs",
        "layerfs/",
        "layerfs/..",
        &format!("other/{share}"),
        &format!("layerfs/{share}/x"),
        &format!("layerfs/{}", share.to_uppercase()),
        &format!(r"layerfs\{share}"),
    ] {
        assert!(
            matches!(Source::open(Ipv4Addr::new(127,0,1,1),bad,"x","y"),Err(e)if e.kind()==ErrorKind::InvalidInput)
        );
    }
}
