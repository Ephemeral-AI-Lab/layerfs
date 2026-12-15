//! The `Busy` an unmount or close meets while a command still runs (#1147):
//! it names the Workspace as its caller writes it, `<sandbox>:<name>` (the
//! kernel path only for a Workspace with no name), and the CLI's spellings,
//! `layerfs workspace cancel` and `--force`, with a fix line only when it has
//! a name (a path is no handle a call takes); a close names the Sandbox and
//! has no fix line.
use layerfs_sandbox::exec::id::ExecId;
use layerfs_sandbox::exec::settle::{settle, unreached};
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
    Running::start(dir, "box", &made, &mut unreached).unwrap()
}

#[test]
fn an_unmount_refusal_names_the_workspace_and_the_cli_spellings() {
    let dir = folder("named");
    let held = running(&dir, "e-named", "aa", Some("web"));
    let refused = settle(&dir, "box", Some("aa"), false, &mut unreached).unwrap_err();
    assert_eq!(refused.code, "Busy");
    assert_eq!(
        refused.message,
        "Workspace box:web still runs 1 command(s): cancel them with \
         `layerfs workspace cancel box:web`, or pass `--force` to cancel them first"
    );
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs workspace cancel box:web")
    );
    assert!(
        !refused.message.contains("workspace.cancel") && !refused.message.contains("force: true")
    );
    drop(held);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_workspace_with_no_name_is_named_by_its_path_and_a_close_by_its_sandbox() {
    let dir = folder("unnamed");
    let held = running(&dir, "e-unnamed", "bb", None);
    let refused = settle(&dir, "box", Some("bb"), false, &mut unreached).unwrap_err();
    assert_eq!(
        refused.message,
        "Workspace box:/layerfs/workspaces/web still runs 1 command(s): cancel them with \
         `layerfs workspace cancel`, or pass `--force` to cancel them first"
    );
    // a path is no handle `workspace cancel` takes: no fix line to run
    assert_eq!(refused.detail.get_text("fix"), None);

    let closed = settle(&dir, "box", None, false, &mut unreached).unwrap_err();
    assert_eq!(
        closed.message,
        "Sandbox box still runs 1 command(s): cancel them with `layerfs workspace cancel` \
         in each Workspace, or pass `--force` to cancel them first"
    );
    assert_eq!(closed.detail.get_text("fix"), None);
    drop(held);
    std::fs::remove_dir_all(&dir).unwrap();
}
