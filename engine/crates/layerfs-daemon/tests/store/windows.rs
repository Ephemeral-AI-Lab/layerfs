//! Stock mount-request tests over the Windows empty-Store provider.
//! Keep preparation I/O outside the request under test.
#[path = "../support/windows_store.rs"]
#[allow(dead_code)] // The registry test also reads the seeded branch.
mod installed;
#[path = "../../../layerfs-store-service/tests/support/sdk.rs"]
#[allow(dead_code)]
pub mod support;

use layerfs_protocol::sdk::{SdkCall, SdkValue as V};
use layerfs_store_service::families::call;
use std::{fs, path::Path};

pub fn lane(label: &str, build: impl FnOnce(&Path) -> usize) -> support::Fixture {
    let host = installed::Fixture::empty(label, true);
    let input = host.directory.join("input");
    fs::create_dir(&input).unwrap();
    assert_eq!(build(&input), 1);
    let fixture = support::Fixture::open(host);
    let name = "lane";
    let invoke = |method: &str, args| {
        call(
            &fixture.service,
            &SdkCall {
                method: method.into(),
                args,
            },
        )
        .unwrap()
    };
    invoke(
        "branch.fork",
        V::map([("project", V::text("windows")), ("name", V::text(name))]),
    );
    // Both upstream fixtures provide one regular file. Apply its
    // actual bytes and name, including the carried-chunk boundary.
    let mut entries = input.read_dir().unwrap();
    let entry = entries.next().unwrap().unwrap();
    assert!(entries.next().is_none() && entry.file_type().unwrap().is_file());
    let leaf = entry.file_name().into_string().unwrap();
    let write = V::map([
        ("op", V::text("write")),
        ("path", V::text(format!("/{leaf}"))),
        ("bytes", V::Bytes(fs::read(entry.path()).unwrap())),
    ]);
    invoke(
        "file.apply",
        V::map([
            ("project", V::text("windows")),
            ("branch", V::text(name)),
            ("changes", V::List(vec![write])),
        ]),
    );
    assert!(!fixture
        .host
        .directory
        .join("1.sqlite")
        .try_exists()
        .unwrap());
    assert!(!fixture
        .host
        .directory
        .join("2.sqlite")
        .try_exists()
        .unwrap());
    fixture
}
