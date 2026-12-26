//! Embed the source identity used to compile the CLI.
use std::path::{Path, PathBuf};
use std::process::Command;

/// Run Git read-only: `--no-optional-locks` stops `git status` refreshing
/// and rewriting the index, so a build never changes the source tree.
fn git(args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .expect("run git for CLI identity");
    assert!(
        output.status.success(),
        "git failed while identifying CLI source"
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8 git identity")
        .trim()
        .to_owned()
}

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg-bin=layerfs=/DELAYLOAD:winfsp-x64.dll");
        println!("cargo:rustc-link-arg-bin=layerfs=delayimp.lib");
    }
    for name in ["LAYERFS_BUILD_COMMIT", "LAYERFS_BUILD_DIRTY"] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    if let Ok(commit) = std::env::var("LAYERFS_BUILD_COMMIT") {
        let dirty =
            std::env::var("LAYERFS_BUILD_DIRTY").expect("build dirty state accompanies commit");
        assert!(
            commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "full build commit"
        );
        assert!(
            matches!(dirty.as_str(), "true" | "false"),
            "boolean build dirty state"
        );
        println!("cargo:rustc-env=LAYERFS_BUILD_COMMIT={commit}");
        println!("cargo:rustc-env=LAYERFS_BUILD_DIRTY={dirty}");
        return;
    }
    // Git's index and refs can change without any Rust input changing.
    // Recheck on every build, including linked worktrees and packed refs.
    // The identity is the repository's (its HEAD and whole `git status`),
    // so watch every tracked file, not only this package's: `ls-files` runs
    // at the top, so its paths are relative to `root`, and `-z` leaves them
    // unquoted (Git quotes a non-ASCII name otherwise).
    let root = git(&["rev-parse", "--show-toplevel"]);
    for path in git(&["-C", &root, "ls-files", "-z"])
        .split('\0')
        .filter(|path| !path.is_empty())
    {
        println!("cargo:rerun-if-changed={root}/{path}");
    }
    // `--git-path` answers relative to this script's directory, the package
    // root, where Cargo also resolves relative paths. Cargo reruns on every
    // build for a path that does not exist: skip a missing `packed-refs`
    // (every ref loose) or index, and watch a packed ref through the nearest
    // directory that exists, where Git writes the ref when it next moves.
    for name in ["HEAD", "index", "packed-refs"] {
        let path = git(&["rev-parse", "--git-path", name]);
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let reference = git(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    let mut path = PathBuf::from(git(&["rev-parse", "--git-path", &reference]));
    while !path.exists() && path.pop() {}
    println!("cargo:rerun-if-changed={}", path.display());
    println!(
        "cargo:rustc-env=LAYERFS_BUILD_COMMIT={}",
        git(&["rev-parse", "HEAD"])
    );
    println!(
        "cargo:rustc-env=LAYERFS_BUILD_DIRTY={}",
        !git(&["status", "--porcelain", "--untracked-files=normal"]).is_empty()
    );
}
