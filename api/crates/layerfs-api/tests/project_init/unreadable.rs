//! A file or folder the caller may not read is named by `project.init` in the
//! same words, whether the Store's calls run in this process or on another
//! machine, and the failure leaves no project and no copy behind.
use super::special::{folder, projects, store};
use super::worker::{call, copies, home_with_box, init_args, serve, shop_on_box, tempdir};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn an_entry_the_caller_may_not_read_is_named_alike_on_both_routes_and_leaves_nothing() {
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: root reads every file");
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = home_with_box("unreadable-home", &listener);
    let root = tempdir("unreadable-box");
    serve(listener, &root);
    shop_on_box(&home, &root);
    store(&home, "here");

    let file = folder("unreadable-file", "secret", |path| {
        std::fs::write(path, "x\n").unwrap();
    });
    let closed = folder("unreadable-folder", "closed", |path| {
        std::fs::create_dir(path).unwrap();
    });
    let init = |project: &str, folder: &Path| {
        call(
            &home,
            "project.init",
            init_args(project, folder),
            &mut |_| {},
        )
    };
    for (folder, odd) in [&file, &closed] {
        mode(odd, 0o000);
        for project in ["shop/web", "here/web"] {
            let refused = init(project, folder).unwrap_err();
            let words = format!("{}: Permission denied (os error 13)", odd.display());
            assert_eq!(refused, ("Failed".to_owned(), words), "{project}");
            assert_eq!(projects(&home), SdkValue::List(Vec::new()), "{project}");
        }
        assert!(copies(&root).is_empty());
        mode(odd, 0o755);
    }
    // readable again, the same call adds the project
    init("here/web", &file.0).unwrap_or_else(|e| panic!("project.init once readable: {e:?}"));
    for path in [&home, &root, &file.0, &closed.0] {
        std::fs::remove_dir_all(path).unwrap();
    }
}
