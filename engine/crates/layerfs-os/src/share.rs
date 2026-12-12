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

/// Whether `text`, a `fuse.conf`, allows `allow_other` to ordinary users,
/// as `fusermount3` reads it: a `#` starts a comment, blanks around a
/// setting are dropped, and `user_allow_other` stands alone on its line.
pub fn allows_other(text: &str) -> bool {
    text.lines().any(|line| {
        let setting = line.split('#').next().unwrap_or_default();
        setting.trim() == USER_ALLOW_OTHER
    })
}

/// [`allows_other`] of the file at `path`; a missing file allows nothing.
/// Any other read failure is returned for the caller to report.
pub fn allows_other_at(path: &Path) -> io::Result<bool> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(allows_other(&text)),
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
        assert!(allows_other("user_allow_other\n"));
        assert!(allows_other(
            "# libfuse\nmount_max = 1000\n  user_allow_other  \n"
        ));
        assert!(allows_other("user_allow_other # for LayerFS\n"));
        assert!(allows_other("user_allow_other"));
    }

    #[test]
    fn a_comment_or_another_word_does_not() {
        assert!(!allows_other(""));
        assert!(!allows_other("#user_allow_other\n"));
        assert!(!allows_other(
            "# user_allow_other - Using the allow_other mount option\n"
        ));
        assert!(!allows_other("user_allow_other=1\n"));
        assert!(!allows_other("no user_allow_other\n"));
    }
}
