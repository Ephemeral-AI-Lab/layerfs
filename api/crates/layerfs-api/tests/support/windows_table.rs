//! Keep the Windows source tree check live even on Unix-only builders.
use std::path::Path;

const FAMILIES: &[(&str, &[&str])] = &[
    ("home", &["init", "get"]),
    ("project", &["init"]),
    ("branch", &["fork"]),
    ("commit", &["get"]),
    (
        "workspace",
        &["mount", "rename", "commit", "unmount", "status"],
    ),
    ("store", &["create"]),
];

fn check_dir(dir: &Path, mut expected: Vec<String>) {
    expected.push("mod.rs".into());
    expected.sort();
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, expected, "{}", dir.display());
    assert!(dir.join("mod.rs").is_file());
}

#[test]
fn windows_sources_are_one_file_per_native_call() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/families");
    let native = root.join("windows");
    check_dir(
        &native,
        FAMILIES.iter().map(|(f, _)| f.to_string()).collect(),
    );
    for &(family, calls) in FAMILIES {
        let mut files = Vec::new();
        for call in calls {
            let file = format!("{call}.rs");
            if matches!(family, "home" | "commit") {
                // These entries have a single implementation for both tables.
                assert!(root.join(family).join(file).is_file());
            } else {
                assert!(native.join(family).join(&file).is_file());
                files.push(file);
            }
        }
        check_dir(&native.join(family), files);
    }
}

#[cfg(windows)]
#[test]
fn windows_calls_match_the_native_table_in_help_order() {
    let actual = layerfs_api::families();
    assert_eq!(actual.len(), FAMILIES.len());
    for (family, &(name, calls)) in actual.iter().zip(FAMILIES) {
        assert_eq!(family.name, name);
        let entries: Vec<_> = family.calls().iter().map(|entry| entry.call).collect();
        assert_eq!(entries, calls, "{name}");
        for entry in family.calls() {
            assert_eq!(entry.family, name);
        }
    }
}
