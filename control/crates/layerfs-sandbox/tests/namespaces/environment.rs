//! A namespaces command's environment: its image's `Env`, recorded once at
//! the Sandbox's create, then LayerFS's own, then the caller's
//! (`linux::environment`), and the image's `Env` as its archive's config
//! blob gives it (`rootfs::environment`). No root and no namespaces: these
//! read bytes and compose lists.
use crate::image::{configured_archive, Scratch, Tar, DIGEST, OTHER};
use layerfs_sandbox::backend::namespaces::linux::{
    environment::{compose, decode, encode, MAX},
    runtime::{search_path, GUEST},
};
use layerfs_sandbox::{rootfs, Image};
use std::{ffi::OsStr, path::Path};

/// The container search path a command starts from with no other.
const CONTAINER: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

fn texts(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|entry| (*entry).to_owned()).collect()
}

fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    (entries.iter())
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

/// `rust:1.85.1-bookworm`'s `Config.Env`.
fn rust_image() -> Vec<String> {
    texts(&[
        "PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        "RUSTUP_HOME=/usr/local/rustup",
        "CARGO_HOME=/usr/local/cargo",
        "RUST_VERSION=1.85.1",
    ])
}

#[test]
fn the_file_keeps_each_named_entry_in_order() {
    let entries = texts(&["PATH=/a:/b", "EMPTY=", "EQUALS=a=b", "SPACE=a b\nc"]);
    let bytes = encode(&entries).unwrap();
    assert_eq!(bytes, b"PATH=/a:/b\0EMPTY=\0EQUALS=a=b\0SPACE=a b\nc\0");
    assert_eq!(decode(&bytes).unwrap(), entries);
    // an image that names none records an empty file, which names none
    assert_eq!(encode(&[]).unwrap(), b"");
    assert_eq!(decode(b"").unwrap(), Vec::<String>::new());
}

#[test]
fn an_entry_without_a_name_and_value_sets_nothing() {
    let bytes = encode(&texts(&["A=1", "NOVALUE", "=nameless", "B=2"])).unwrap();
    assert_eq!(decode(&bytes).unwrap(), texts(&["A=1", "B=2"]));
}

#[test]
fn what_no_environment_can_carry_is_refused() {
    assert!(encode(&texts(&["A=x\0y"])).is_err());
    assert!(encode(&texts(&[&format!("A={}", "x".repeat(MAX))])).is_err());
    // a file encode never writes
    for bytes in [
        &b"A=1"[..],
        b"A=1\0\0",
        b"\0",
        b"=1\0",
        b"NOVALUE\0",
        b"A=\xff\0",
    ] {
        assert!(decode(bytes).is_err(), "{bytes:?}");
    }
    assert!(decode(&vec![b'a'; MAX + 1]).is_err());
}

#[test]
fn a_command_starts_from_the_container_path_without_an_image_environment() {
    let own = texts(&["HOME=/layerfs/home", "X=1"]);
    assert_eq!(
        compose(CONTAINER, &[], &own),
        pairs(&[("PATH", CONTAINER), ("HOME", "/layerfs/home"), ("X", "1")])
    );
}

#[test]
fn the_image_path_replaces_the_default_and_its_variables_follow() {
    let composed = compose(CONTAINER, &rust_image(), &texts(&["HOME=/layerfs/home"]));
    assert_eq!(
        composed,
        pairs(&[
            (
                "PATH",
                "/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            ),
            ("RUSTUP_HOME", "/usr/local/rustup"),
            ("CARGO_HOME", "/usr/local/cargo"),
            ("RUST_VERSION", "1.85.1"),
            ("HOME", "/layerfs/home"),
        ])
    );
    // the runtime layer's `bin` still ends it, once
    let path = &composed[0].1;
    assert_eq!(
        search_path(OsStr::new(path), Path::new(GUEST)),
        format!("{path}:/layerfs/tools/bin").as_str()
    );
}

#[test]
fn layerfs_home_beats_the_image_and_the_caller_beats_both() {
    let image = texts(&[
        "HOME=/root",
        "PATH=/image/bin",
        "LANG=C.UTF-8",
        "KEEP=image",
    ]);
    // LayerFS's `HOME` comes first in the request, the caller's variables
    // after it
    let own = texts(&[
        "HOME=/layerfs/home",
        "PATH=/caller/bin",
        "LANG=en_US.UTF-8",
        "NEW=caller",
    ]);
    assert_eq!(
        compose(CONTAINER, &image, &own),
        pairs(&[
            ("PATH", "/caller/bin"),
            ("HOME", "/layerfs/home"),
            ("LANG", "en_US.UTF-8"),
            ("KEEP", "image"),
            ("NEW", "caller"),
        ])
    );
    // a caller's own `HOME` wins over LayerFS's
    let own = texts(&["HOME=/layerfs/home", "HOME=/caller/home"]);
    assert_eq!(
        compose(CONTAINER, &image, &own)[1],
        ("HOME".to_owned(), "/caller/home".to_owned())
    );
}

#[test]
fn an_image_that_repeats_a_name_keeps_its_last_value() {
    let image = texts(&["A=1", "B=2", "A=3"]);
    assert_eq!(
        compose(CONTAINER, &image, &[]),
        pairs(&[("PATH", CONTAINER), ("A", "3"), ("B", "2")])
    );
}

#[test]
fn the_archive_config_gives_the_image_environment() {
    let scratch = Scratch::new("environment");
    let layers = || vec![Tar::new().file("etc/marker", 0o644, b"x\n").finish()];
    let config = br#"{"architecture":"amd64","config":{"User":"","Env":["PATH=/usr/local/cargo/bin:/usr/bin","CARGO_HOME=/usr/local/cargo"],"Cmd":["bash"]},"os":"linux"}"#;
    let path = configured_archive(&scratch.base, "image", DIGEST, config, layers());
    let image = |digest: &str| Image::parse(digest).unwrap();
    assert_eq!(
        rootfs::environment(&path, &image(DIGEST)).unwrap(),
        Some(texts(&[
            "PATH=/usr/local/cargo/bin:/usr/bin",
            "CARGO_HOME=/usr/local/cargo"
        ]))
    );
    // an image the archive does not hold has none here
    assert_eq!(rootfs::environment(&path, &image(OTHER)).unwrap(), None);
    // a config with no `Env`, or a null one, names none
    for (name, config) in [
        ("plain", &br#"{"architecture":"amd64","os":"linux"}"#[..]),
        ("null", br#"{"config":{"Env":null}}"#),
        ("no-config", br#"{"config":null}"#),
    ] {
        let path = configured_archive(&scratch.base, name, DIGEST, config, layers());
        assert_eq!(
            rootfs::environment(&path, &image(DIGEST)).unwrap(),
            Some(Vec::new()),
            "{name}"
        );
    }
    // a config that names `Env` twice is refused, never merged
    let twice = br#"{"config":{"Env":["A=1"],"Env":["A=2"]}}"#;
    let path = configured_archive(&scratch.base, "twice", DIGEST, twice, layers());
    assert!(rootfs::environment(&path, &image(DIGEST)).is_err());
}
