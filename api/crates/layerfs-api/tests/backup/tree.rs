//! `home get --with tree` answers each bucket's provider, and in its long
//! form the URL it was connected with and its key's id, from the record
//! alone (#1171): an r2 bucket with a jurisdiction, an S3 endpoint with a
//! prefix, a record written before 2.0 with no key id, and one that cannot
//! be read. The key's secret is never answered. Nothing is sent.
use layerfs_api::home::{self, paths, write_record};
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

fn tempdir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-backup-tree-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// The tree's buckets, in the long form with `detail`.
fn buckets(home: &std::path::Path, detail: bool) -> Vec<SdkValue> {
    let mut args = vec![("with".to_owned(), SdkValue::List(vec![t("tree")]))];
    if detail {
        args.push(("detail".to_owned(), SdkValue::Bool(true)));
    }
    let answer = layerfs_api::call(
        Some(crate::root::root_of(home)),
        "home.get",
        SdkValue::Map(args),
        &mut |_| {},
    )
    .unwrap_or_else(|refusal| panic!("{refusal:?}"));
    assert!(
        !format!("{answer:?}").contains("s3cr3t"),
        "the secret is answered: {answer:?}"
    );
    match answer.get("tree").and_then(|tree| tree.get("buckets")) {
        Some(SdkValue::List(rows)) => rows.clone(),
        other => panic!("{other:?}"),
    }
}

/// A bucket's name, provider, URL and key id.
type Seen<'a> = (
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
);

fn keys(row: &SdkValue) -> Vec<&str> {
    match row {
        SdkValue::Map(fields) => fields.iter().map(|(key, _)| key.as_str()).collect(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_tree_answers_a_bucket_s_url_and_key_id_never_its_secret() {
    let home = tempdir();
    home::open(&home).unwrap();
    let record = |name: &str, fields: &[(&str, SdkValue)]| {
        let mut all = vec![("name", t(name))];
        all.extend(fields.iter().cloned());
        let fields = all.into_iter().map(|(key, value)| (key.to_owned(), value));
        let record = SdkValue::Map(fields.collect());
        write_record(&paths::bucket_record(&home, name), &record).unwrap();
    };
    record(
        "eu",
        &[
            ("provider", t("r2")),
            ("account", t("3f9a1c2e")),
            ("jurisdiction", t("eu")),
            ("bucket", t("backups")),
            ("prefix", t("")),
            ("access_key", t("9c3e77d1")),
        ],
    );
    record(
        "lab",
        &[
            ("provider", t("minio")),
            ("endpoint", t("http://lab:9000")),
            ("bucket", t("layerfs")),
            ("prefix", t("home-a/x")),
            ("region", t("us-east-1")),
            ("access_key", t("labuser")),
        ],
    );
    // written before 2.0: no key id
    record(
        "old",
        &[
            ("provider", t("minio")),
            ("endpoint", t("https://s3.example.com")),
            ("bucket", t("old")),
            ("prefix", t("")),
        ],
    );
    let bad = paths::bucket_record(&home, "bad");
    std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
    std::fs::write(&bad, "not json").unwrap();
    for name in ["eu", "lab", "old"] {
        layerfs_store::backup::bucket::secret::write(&home, name, "s3cr3t").unwrap();
    }

    // the short form is unchanged: a record that cannot be read names no
    // provider
    for row in buckets(&home, false) {
        let want: &[&str] = match row.get_text("bucket") {
            Some("bad") => &["bucket", "id"],
            _ => &["bucket", "id", "provider"],
        };
        assert_eq!(keys(&row), want, "{row:?}");
    }
    let long = buckets(&home, true);
    let seen: Vec<Seen> = (long.iter())
        .map(|row| {
            assert_eq!(
                keys(row),
                ["bucket", "id", "provider", "url", "access_key"],
                "{row:?}"
            );
            (
                row.get_text("bucket"),
                row.get_text("provider"),
                row.get_text("url"),
                row.get_text("access_key"),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (Some("bad"), None, None, None),
            (
                Some("eu"),
                Some("r2"),
                Some("r2://3f9a1c2e/backups?jurisdiction=eu"),
                Some("9c3e77d1")
            ),
            (
                Some("lab"),
                Some("minio"),
                Some("http://lab:9000/layerfs/home-a/x"),
                Some("labuser")
            ),
            (
                Some("old"),
                Some("minio"),
                Some("https://s3.example.com/old"),
                None
            ),
        ]
    );
    std::fs::remove_dir_all(home).unwrap();
}
