//! What lets processes other than a host mount's owner enter it
//! (LayerFS #1207): libfuse's administrator setting and whether this kernel
//! is WSL's, whose `\\wsl.localhost` server (`plan9`) runs as root and
//! enters a FUSE mount only through `allow_other`. Both are only read here.
use std::{fs, io, path::Path};

/// The file libfuse 3's setuid `fusermount3` reads its settings from.
pub const FUSE_CONF: &str = "/etc/fuse.conf";
/// The setting in [`FUSE_CONF`] that lets an ordinary user mount with
/// `allow_other`.
pub const USER_ALLOW_OTHER: &str = "user_allow_other";
/// The kernel release, which names `microsoft` on WSL.
const OS_RELEASE: &str = "/proc/sys/kernel/osrelease";

/// The most a line of [`FUSE_CONF`] may take, its newline included:
/// `fusermount3` reads it with `fgets` into a 256-byte buffer.
const LINE_READ: usize = 255;

/// Whether `conf`, the bytes of a `fuse.conf`, allows `allow_other` to
/// ordinary users exactly as `fusermount3` decides it (libfuse 3
/// `util/fusermount.c`, `read_conf`, `strip_line`, `parse_line`). Each
/// `fgets` read takes up to [`LINE_READ`] bytes, through a newline, and is
/// cut at its first NUL (`strlen`). Only a read that starts a line and ends
/// in its newline is a setting: a line too long for one read, and a last
/// line with no newline, are skipped. A setting is cut at `#`, stripped of
/// C `isspace` blanks at both ends, and must then be `user_allow_other`.
pub fn allows_other(conf: &[u8]) -> bool {
    let mut rest = conf;
    let mut at_line_start = true;
    let mut allowed = false;
    while !rest.is_empty() {
        let window = &rest[..rest.len().min(LINE_READ)];
        let taken = window
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(window.len(), |newline| newline + 1);
        let (read, tail) = rest.split_at(taken);
        rest = tail;
        let read = read.split(|byte| *byte == 0).next().unwrap_or_default();
        let whole = read.last() == Some(&b'\n');
        if at_line_start && whole {
            allowed |= setting(read) == USER_ALLOW_OTHER.as_bytes();
        }
        at_line_start = whole;
    }
    allowed
}

/// `strip_line`: the part before `#`, without C `isspace` blanks at either
/// end (`\v` among them, which `u8::is_ascii_whitespace` leaves).
fn setting(read: &[u8]) -> &[u8] {
    let blank = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let before = read.split(|byte| *byte == b'#').next().unwrap_or_default();
    let start = before.iter().position(|byte| !blank(byte));
    let end = before.iter().rposition(|byte| !blank(byte));
    match (start, end) {
        (Some(start), Some(end)) => &before[start..=end],
        _ => &[],
    }
}

/// [`allows_other`] of the file at `path`; a missing file allows nothing.
/// Any other read failure is returned for the caller to report.
pub fn allows_other_at(path: &Path) -> io::Result<bool> {
    match fs::read(path) {
        Ok(conf) => Ok(allows_other(&conf)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// [`allows_other_at`] of this host's [`FUSE_CONF`].
pub fn allows_other_here() -> io::Result<bool> {
    allows_other_at(Path::new(FUSE_CONF))
}

/// Whether this Linux kernel is WSL's: its release names `microsoft`.
/// An unreadable release says no.
pub fn wsl() -> bool {
    fs::read_to_string(OS_RELEASE)
        .is_ok_and(|release| release.to_ascii_lowercase().contains("microsoft"))
}

#[cfg(test)]
mod tests {
    use super::allows_other;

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
}
