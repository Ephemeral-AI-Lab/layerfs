//! Count only the export on an open Store. Setup and checking bytes are outside the window.
use super::connect::{ok, t, tempdir};
use crate::postgres_url::TestDatabase;
use layerfs_store::admin::open::{args::OpenArgs, service::with_service};
use layerfs_store::admin::record::store::StoreRecord;
use std::fs;
use std::path::Path;

#[test]
fn postgresql_export_folder_trips() {
    check_export(
        "quick",
        |source| {
            for n in 0..30 {
                fs::write(
                    source.join(n.to_string()),
                    format!("file {n}\n").repeat(100),
                )
                .unwrap();
            }
        },
        false,
    );
}

/// The large cases share one Store. The default tier runs them, quick does not.
#[test]
fn postgresql_large_export_and_historical_copy() {
    check_export(
        "large",
        |source| {
            let files = source.join("files");
            for folder in 0..10 {
                let dir = files.join(folder.to_string());
                fs::create_dir_all(&dir).unwrap();
                for n in 0..100 {
                    let mut bytes = vec![n as u8; 1024 * (1 + n % 8)];
                    bytes[0] = folder;
                    fs::write(dir.join(n.to_string()), bytes).unwrap();
                }
            }
            for n in 0..100 {
                fs::write(files.join(format!("medium-{n}")), vec![n; 200 * 1024]).unwrap();
            }
            let single = files.join("single");
            fs::create_dir(&single).unwrap();
            fs::write(single.join("one"), b"same").unwrap();
            fs::write(files.join("two"), b"same").unwrap();
            std::os::unix::fs::symlink("single/one", files.join("link")).unwrap();
            let mut file = fs::File::create(files.join("large")).unwrap();
            use std::io::Write;
            for n in 0..64 {
                file.write_all(&vec![n; 1024 * 1024]).unwrap();
            }
        },
        true,
    );
}

#[test]
fn postgresql_single_file_export() {
    check_export(
        "single",
        |source| fs::write(source.join("one"), b"one").unwrap(),
        false,
    );
}

#[test]
fn postgresql_historical_copy_before_export() {
    check_export(
        "historical",
        |source| {
            let files = source.join("files");
            fs::create_dir(&files).unwrap();
            for i in 0..65 {
                fs::write(files.join(format!("{i:02}")), [i as u8; 4096]).unwrap();
            }
        },
        true,
    );
}

fn check_export(tag: &str, populate: impl FnOnce(&Path), copy: bool) {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let db = TestDatabase::create(&url, "export_trips");
    let dir = tempdir(tag);
    let home = dir.join("home");
    crate::root::made(&home);
    let source = dir.join("source");
    let dest = dir.join("export");
    fs::create_dir(&source).unwrap();
    populate(&source);
    ok(
        &home,
        "store.connect",
        &[
            ("store", t("pg")),
            ("url", t(&db.pg.address)),
            ("user", t(&db.pg.user)),
            ("password", t(&db.pg.password)),
        ],
    );
    let initial = ok(
        &home,
        "project.init",
        &[
            ("project", t("pg/test")),
            ("folder", t(source.to_str().unwrap())),
        ],
    );
    let record = StoreRecord::of(&home, "pg").unwrap();
    let open = OpenArgs::of_record(&home, "pg", &record)
        .unwrap()
        .with_project("test");
    let project = ("project", t("pg/test"));
    if copy {
        ok(
            &home,
            "branch.fork",
            &[project.clone(), ("name", t("work"))],
        );
    }
    let historical = tag == "historical";
    let changed = historical.then(|| {
        ok(
            &home,
            "file.write",
            &[
                project.clone(),
                ("branch", t("work")),
                ("path", t("/files/64")),
                ("content", t("changed")),
            ],
        )
    });
    with_service(&open, |service| {
        let total = || {
            let work = service.opened.diagnostics().unwrap();
            work.writer.round_trips + work.readers.iter().map(|r| r.round_trips).sum::<u64>()
        };
        let before = total();
        if let Some(changed) = changed.as_ref() {
            let commit = initial.get_text("commit").unwrap();
            ok(
                &home,
                "file.cp",
                &[
                    project.clone(),
                    ("branch", t("work")),
                    ("path", t("/files")),
                    ("to", t("/copied")),
                    ("from", t(commit)),
                ],
            );
            let copied = total();
            ok(
                &home,
                "project.export",
                &[
                    project.clone(),
                    ("branch", t("work")),
                    ("at", t(commit)),
                    ("path", t("/files")),
                    ("build_against", t(changed.get_text("commit").unwrap())),
                    ("destination", t(dest.to_str().unwrap())),
                ],
            );
            assert_eq!(copied - before, 153, "isolated historical file.cp");
            assert_eq!(total() - copied, 35, "export at the original commit");
            return Ok(());
        }
        if tag == "single" {
            ok(
                &home,
                "project.export",
                &[
                    project.clone(),
                    ("path", t("/one")),
                    ("destination", t(dest.to_str().unwrap())),
                ],
            );
            assert_eq!(total() - before, 21, "single-file project.export");
            return Ok(());
        }
        ok(
            &home,
            "project.export",
            &[project.clone(), ("destination", t(dest.to_str().unwrap()))],
        );
        let exported = total();
        if copy {
            ok(
                &home,
                "file.cp",
                &[
                    project.clone(),
                    ("branch", t("work")),
                    ("path", t("/files")),
                    ("to", t("/copied")),
                    ("from", t("main")),
                ],
            );
            let copied = total();
            assert_eq!(exported - before, 1389, "large project.export");
            assert_eq!(copied - exported, 3139, "large file.cp --from main");
        } else {
            assert_eq!(
                exported - before,
                49,
                "project.export on an open PostgreSQL Store"
            );
        }
        Ok(())
    })
    .unwrap();
    if tag == "single" {
        assert_eq!(fs::read(&dest).unwrap(), b"one");
    } else if historical {
        check_tree(&source.join("files"), &dest);
    } else {
        check_tree(&source, &dest);
    }
    if copy {
        let copied = dir.join("copy");
        ok(
            &home,
            "project.export",
            &[
                project,
                ("branch", t("work")),
                ("path", t("/copied")),
                ("destination", t(copied.to_str().unwrap())),
            ],
        );
        check_tree(&source.join("files"), &copied);
    }
    fs::remove_dir_all(dir).unwrap();
}

fn check_tree(source: &Path, dest: &Path) {
    assert_eq!(
        fs::read_dir(source).unwrap().count(),
        fs::read_dir(dest).unwrap().count()
    );
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let other = dest.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_symlink() {
            assert_eq!(fs::read_link(path).unwrap(), fs::read_link(other).unwrap());
        } else if kind.is_dir() {
            check_tree(&path, &other);
        } else {
            assert!(
                fs::read(&path).unwrap() == fs::read(other).unwrap(),
                "{}",
                path.display()
            );
        }
    }
}
