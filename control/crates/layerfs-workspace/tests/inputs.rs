//! What `workspace.mount` and `workspace.exec` check and keep before any
//! daemon is asked (call surface 2.0): a Workspace's default name from its
//! Branch, the folder a command starts in, its environment, and a stream
//! past the 1 MiB inline window spilled to a named file with its tail kept.
use layerfs_sandbox::exec::output::{self, Place, Spool, INLINE};
use layerfs_workspace::exec::run::{checked_env, start_folder};
use layerfs_workspace::route::send::default_name;
use std::io::Write;

#[test]
fn a_default_name_is_the_branch_s_made_valid() {
    let name = |branch: &str| default_name("shop/api", "sb", branch).map(|n| n.as_str().to_owned());
    assert_eq!(name("dev").unwrap(), "dev");
    assert_eq!(name("Feature/Login").unwrap(), "feature-login");
    assert_eq!(name("-.v2_").unwrap(), "v2");
    assert_eq!(name(&"a".repeat(80)).unwrap().len(), 63);
    let refused = name("__").unwrap_err();
    assert_eq!(refused.code, "InvalidInput");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs workspace mount shop/api __ --sandbox sb --name <name>")
    );
}

#[test]
fn a_command_starts_in_a_folder_of_the_workspace() {
    let root = "/w/1";
    assert_eq!(start_folder(root, None).unwrap(), "/w/1");
    assert_eq!(start_folder(root, Some("/")).unwrap(), "/w/1");
    assert_eq!(
        start_folder(root, Some("src/app/")).unwrap(),
        "/w/1/src/app"
    );
    assert_eq!(start_folder(root, Some("/src")).unwrap(), "/w/1/src");
    for bad in ["..", "src/../..", "a//b", "./a", "a\0b"] {
        let refused = start_folder(root, Some(bad)).unwrap_err();
        assert_eq!(refused.code, "InvalidInput", "{bad:?}");
    }
}

#[test]
fn env_is_k_equals_v() {
    let env = |entries: &[&str]| {
        let entries: Vec<String> = entries.iter().map(|e| (*e).to_owned()).collect();
        checked_env(&entries).map_err(|r| r.code)
    };
    assert_eq!(env(&["A=1", "_B=", "C_2=x=y"]), Ok(()));
    for bad in ["A", "=1", "1A=x", "A-B=1", "A=\0"] {
        assert_eq!(env(&[bad]), Err("InvalidInput".to_owned()), "{bad:?}");
    }
}

#[test]
fn a_stream_past_the_window_spills_to_its_file_and_keeps_its_tail() {
    let scratch = std::env::temp_dir().join(format!("lfs-spool-{}", std::process::id()));
    let tmp = scratch.join("tmp");
    let folder = output::folder(tmp.to_str().unwrap(), "ws1").unwrap();
    assert_eq!(folder, scratch.join("exec").join("ws1"));
    let place = Place {
        folder: folder.clone(),
        exec: "exec-0000000000000001".to_owned(),
    };
    let mut stdout = Spool::at(Some(&place), "stdout");
    let mut stderr = Spool::at(Some(&place), "stderr");
    let size = 3 * INLINE + 5;
    for at in 0..size / 4096 + 1 {
        let left = size - (at * 4096).min(size);
        let chunk = vec![b'a' + (at % 26) as u8; left.min(4096)];
        stdout.write_all(&chunk).unwrap();
    }
    stderr.write_all(b"small\n").unwrap();
    let fields = output::fields(stdout, stderr).unwrap();
    let get = |name: &str| {
        fields
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
    };
    use layerfs_protocol::sdk::SdkValue;
    assert_eq!(get("stdout"), Some(SdkValue::Null));
    let Some(SdkValue::Text(tail)) = get("stdoutTail") else {
        panic!("{fields:?}")
    };
    assert_eq!(tail.len(), INLINE);
    let file = folder.join("exec-0000000000000001.stdout");
    assert_eq!(
        get("stdoutFile"),
        Some(SdkValue::Text(file.display().to_string()))
    );
    let kept = std::fs::read(&file).unwrap();
    assert_eq!(kept.len(), size);
    assert!(kept.ends_with(tail.as_bytes()));
    assert_eq!(get("stdoutBytes"), Some(SdkValue::Int(size as i64)));
    assert_eq!(get("stderr"), Some(SdkValue::Text("small\n".to_owned())));
    assert_eq!(get("stderrFile"), None);
    // nothing reads the spill back: no id for paging it (#1274)
    assert_eq!(get("output"), None);
    // the Workspace's unmount removes its output folder
    output::remove(tmp.to_str().unwrap(), "ws1").unwrap();
    assert!(!folder.exists());
    output::remove(tmp.to_str().unwrap(), "ws1").unwrap();
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A host mount's `fix` mounts at the folder the refused mount named, as
/// one shell word, under the name it gave when that is valid (#1653): each
/// is refused before any effect, so no daemon or Store is needed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_host_mount_s_fix_keeps_its_path_and_name() {
    use layerfs_home::reply::events::Events;
    use layerfs_workspace::route::send::{mount, MountRequest};
    if layerfs_home::lock::flock::euid() == 0 {
        eprintln!("NOT_RUN: a host mount runs as an ordinary user, never as root");
        return;
    }
    let root = std::env::temp_dir().join(format!("layerfs-host-fix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (home, folder) = (root.join("home"), root.join("it's here"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.to_str().unwrap();
    let path = format!("'{}'", path.replace('\'', "'\\''"));
    let fix = |branch: &str, name: Option<&str>| {
        let request = MountRequest {
            project: "shop/api".to_owned(),
            host: true,
            path: Some(folder.to_str().unwrap().to_owned()),
            branch: Some(branch.to_owned()),
            name: name.map(str::to_owned),
            ..MountRequest::default()
        };
        let mut quiet = |_| {};
        let refusal = match mount(&home, &mut Events::new(&mut quiet), &request) {
            Ok(_) => panic!("a mount of {branch}"),
            Err(refusal) => refusal,
        };
        assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
        refusal
            .detail
            .get_text("fix")
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(
        fix("main", Some("w1")),
        format!(
            "layerfs branch fork shop/api work && layerfs workspace mount shop/api work --host --path {path} --name w1"
        )
    );
    // a name no Workspace can have is left out: the mount takes `work`
    assert_eq!(
        fix("main", Some("con")),
        format!(
            "layerfs branch fork shop/api work && layerfs workspace mount shop/api work --host --path {path}"
        )
    );
    // a Branch whose default Workspace name is reserved
    assert_eq!(
        fix("con", None),
        format!("layerfs workspace mount shop/api con --host --path {path} --name <name>")
    );
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    std::fs::remove_dir_all(&root).unwrap();
}
