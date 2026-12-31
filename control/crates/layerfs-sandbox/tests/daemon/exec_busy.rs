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

/// The id of a damaged record never becomes a path: nothing is made outside
/// the Sandbox's folder, and it does not stop the removal of the Sandbox.
#[test]
fn an_id_that_is_no_name_is_never_a_path() {
    use layerfs_sandbox::record::WorkspaceRecord;
    let dir = folder("damaged");
    let sandbox = dir.join("box");
    std::fs::create_dir_all(sandbox.join("workspace")).unwrap();
    let id = "../../outside";
    let of = (("app", "shop"), ("b1", "/w"));
    WorkspaceRecord::mounted(id.to_owned(), None, of.0, of.1, 1)
        .write(&sandbox.join("workspace/damaged.json"))
        .unwrap();
    layerfs_sandbox::exec::settle::cancel_all(&sandbox, "box", None).unwrap();
    assert!(layerfs_sandbox::record::exec::is_closed(&sandbox, "damaged").unwrap());
    assert!(!dir.join("outside").exists());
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
