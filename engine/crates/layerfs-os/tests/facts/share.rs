//! `share::allows_other` reads `/etc/fuse.conf` exactly as `fusermount3`
//! does (libfuse 3 `read_conf`, #1207).
#![cfg(target_os = "linux")]
use layerfs_os::share::{allows_other, ADD_USER_ALLOW_OTHER, FUSE_CONF};
use std::{fs, path::Path, process::Command};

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

/// [`ADD_USER_ALLOW_OTHER`] for `conf` instead of `/etc/fuse.conf`, each
/// `sudo ` replaced by `sudo`; the real file is never named, so a run as
/// root cannot touch it.
fn commands(conf: &Path, sudo: &str) -> String {
    let script = ADD_USER_ALLOW_OTHER
        .replace("sudo ", sudo)
        .replace(FUSE_CONF, conf.to_str().unwrap());
    assert!(!script.contains(FUSE_CONF), "{script}");
    script
}

fn run(script: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(script)
        .status()
        .unwrap()
        .success()
}

/// The commands a refusal gives (#1227), run without `sudo` on copies:
/// whatever the file ended with, or with no file, two runs leave one line
/// `fusermount3` reads and every earlier line as it was; a symbolic link
/// stays one.
#[test]
fn the_suggested_commands_leave_a_line_fusermount3_reads() {
    let folder = std::env::temp_dir().join(format!("layerfs-share-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let cases: [(&str, Option<&[u8]>); 7] = [
        ("stock", Some(b"# libfuse\n#user_allow_other\n")),
        ("stock-unended", Some(b"# libfuse\n#user_allow_other")),
        ("printf", Some(b"mount_max = 1000\nuser_allow_other")),
        ("allowed-unended", Some(b"user_allow_other")),
        ("allowed", Some(b"user_allow_other\n")),
        ("empty", Some(b"")),
        ("missing", None),
    ];
    for (name, before) in cases {
        let conf = folder.join(name);
        if let Some(before) = before {
            fs::write(&conf, before).unwrap();
        }
        let script = commands(&conf, "");
        for _ in 0..2 {
            assert!(run(&script), "{name}");
        }
        let after = fs::read(&conf).unwrap();
        assert!(allows_other(&after), "{name}");
        let text = String::from_utf8(after).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines
                .iter()
                .filter(|line| **line == "user_allow_other")
                .count(),
            1,
            "{name}"
        );
        assert!(text.ends_with('\n'), "{name}");
        let kept = String::from_utf8(before.unwrap_or_default().to_vec()).unwrap();
        for line in kept.lines().filter(|line| *line != "user_allow_other") {
            assert!(lines.contains(&line), "{name}: {line}");
        }
    }
    let real = folder.join("real");
    fs::write(&real, b"#user_allow_other").unwrap();
    let link = folder.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(run(&commands(&link, "")));
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(allows_other(&fs::read(&real).unwrap()));
    fs::remove_dir_all(&folder).unwrap();
}

/// A first step that fails (here its `sudo` is refused) fails the whole: the
/// second step's `grep`, which matches an unended line, cannot report
/// success over it, and nothing is written (#1227 review).
#[test]
fn a_failed_first_step_fails_the_commands() {
    let folder = std::env::temp_dir().join(format!("layerfs-share-fail-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let conf = folder.join("allowed-unended");
    fs::write(&conf, b"user_allow_other").unwrap();
    let script = format!("deny() {{ return 1; }}; {}", commands(&conf, "deny "));
    assert!(!run(&script));
    assert_eq!(fs::read(&conf).unwrap(), b"user_allow_other");
    fs::remove_dir_all(&folder).unwrap();
}
