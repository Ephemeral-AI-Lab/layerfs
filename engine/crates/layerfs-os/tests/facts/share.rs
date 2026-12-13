//! `share::allows_other` reads `/etc/fuse.conf` exactly as `fusermount3`
//! does (libfuse 3 `read_conf`, #1207).
#![cfg(target_os = "linux")]
use layerfs_os::share::allows_other;

#[test]
fn the_setting_alone_on_its_line_allows() {
    assert!(allows_other(b"user_allow_other\n"));
    assert!(allows_other(
        b"# libfuse\nmount_max = 1000\n  user_allow_other  \n"
    ));
    assert!(allows_other(b"user_allow_other # for LayerFS\n"));
    assert!(allows_other(b"\x0b\tuser_allow_other\r\n"));
    // the longest line one read takes: 254 bytes and its newline
    let longest = format!("{:<254}\n", "user_allow_other");
    assert!(allows_other(longest.as_bytes()));
}

#[test]
fn a_comment_or_another_word_does_not() {
    assert!(!allows_other(b""));
    assert!(!allows_other(b"#user_allow_other\n"));
    assert!(!allows_other(
        b"# user_allow_other - Using the allow_other mount option\n"
    ));
    assert!(!allows_other(b"user_allow_other=1\n"));
    assert!(!allows_other(b"no user_allow_other\n"));
}

/// What `printf user_allow_other | sudo tee -a /etc/fuse.conf` leaves:
/// `fusermount3` skips a last line with no newline, and so must we.
#[test]
fn a_line_fusermount3_skips_does_not() {
    assert!(!allows_other(b"user_allow_other"));
    assert!(!allows_other(b"mount_max = 1000\nuser_allow_other"));
    // one byte too long for one read: skipped, and so is the rest of it
    let long = format!("{:<255}\n", "user_allow_other");
    assert!(!allows_other(long.as_bytes()));
    // the line after a long one is read again
    assert!(allows_other(format!("{long}user_allow_other\n").as_bytes()));
    // `strlen` stops at a NUL: that read has no newline, so the next
    // read is taken as the rest of the same line
    assert!(!allows_other(b"user_allow_other\0\nuser_allow_other\n"));
}
