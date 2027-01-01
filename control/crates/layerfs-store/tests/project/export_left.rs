//! What an export could not remove goes with the next one, also in the same
//! process: nobody owns the tracking record of a folder that was left.
use layerfs_home::disk::{self, paths};
use layerfs_home::names::ProjectRef;
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::data::project::export::{run as export, ProjectExport};
use layerfs_store::data::project::init::run::{init, ProjectInit};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

#[test]
fn a_folder_an_export_could_not_remove_goes_with_the_next_one() {
    let temp = std::env::temp_dir().join(format!("lfs-export-left-{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp);
    let [home, source, parent] = ["home", "source", "parent"].map(|name| temp.join(name));
    for dir in [&temp, &home, &source, &parent] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    disk::open(&home).unwrap();
    create(&home, "s", None).unwrap();
    fs::write(source.join("a.txt"), b"exported\n").unwrap();
    let project = || ProjectRef::parse("s/p").unwrap();
    let request = ProjectInit {
        project: project(),
        folder: source.display().to_string(),
        timeout: Some(60_000),
    };
    init(&home, &mut Events::new(&mut |_| {}), &request).unwrap();
    let export_to = |dest: &Path, seen: &mut dyn FnMut()| {
        let mut sink = |_: SdkValue| seen();
        let request = ProjectExport {
            project: project(),
            destination: dest.display().to_string(),
            branch: None,
            at: None,
            build_against: None,
            path: None,
        };
        export(&home, &mut Events::new(&mut sink), &request)
    };
    let left = || {
        let records = paths::store_dir(&home, "s").join("export-staging");
        let hidden = |e: &fs::DirEntry| e.file_name().as_encoded_bytes().starts_with(b".layerfs-");
        let folders = fs::read_dir(&parent).unwrap().flatten().filter(hidden);
        (folders.count(), fs::read_dir(records).unwrap().count())
    };

    // while it writes, its parent closes: it can neither take its place nor
    // be removed from there
    let mode = |mode| fs::set_permissions(&parent, fs::Permissions::from_mode(mode)).unwrap();
    let mut close = || {
        if left().0 > 0 {
            mode(0o500);
        }
    };
    let root = fs::metadata(&parent).unwrap().uid() == 0;
    let refused = export_to(&parent.join("first"), &mut close);
    mode(0o700);
    if !root {
        refused.unwrap_err();
        assert_eq!(left(), (1, 1), "the folder and its record stay");
    }
    export_to(&temp.join("next"), &mut || {}).unwrap();
    assert_eq!(left(), (0, 0), "the next export removes both");
    fs::remove_dir_all(&temp).unwrap();
}
