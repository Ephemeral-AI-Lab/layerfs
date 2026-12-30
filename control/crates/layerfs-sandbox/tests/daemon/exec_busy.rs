//! Only Sandbox removal can refuse live commands. Workspace cleanup marks
//! just the commands of the departing generation.
use layerfs_sandbox::exec::id::ExecId;
use layerfs_sandbox::exec::settle::settle;
use layerfs_sandbox::record::exec::{ExecRecord, Running};
use std::path::{Path, PathBuf};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-exec-busy-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One command this process owns, in Workspace `workspace` named `name`.
fn running(dir: &Path, id: &str, workspace: &str, name: Option<&str>) -> Running {
    let id = ExecId::parse(id).unwrap();
    let made = ExecRecord::new(&id, workspace, ("/layerfs/workspaces/web", name)).started_by(
        Some("t"),
        None,
        "sleep 20",
    );
    Running::start(dir, "box", &made).unwrap()
}

#[test]
fn workspace_cleanup_cancels_only_its_own_commands() {
    let dir = folder("named");
    let held = running(&dir, "e-named", "aa", Some("web"));
    let other = running(&dir, "e-other", "bb", None);
    layerfs_sandbox::exec::settle::cancel_all(&dir, "box", Some("aa")).unwrap();
    assert!(held.end().unwrap());
    assert!(!other.end().unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sandbox_removal_names_the_sandbox_and_the_cli_spellings() {
    let dir = folder("unnamed");
    let held = running(&dir, "e-unnamed", "bb", None);
    let closed = settle(&dir, "box", false).unwrap_err();
    assert_eq!(closed.code, "Busy");
    assert_eq!(
        closed.message,
        "Sandbox box still runs 1 command(s): cancel them with `layerfs workspace cancel` \
         in each Workspace, or pass `--force` to cancel them first"
    );
    assert_eq!(closed.detail.get_text("fix"), None);
    drop(held);
    std::fs::remove_dir_all(&dir).unwrap();
}
