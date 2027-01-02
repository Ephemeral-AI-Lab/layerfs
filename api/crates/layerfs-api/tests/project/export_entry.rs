//! The caller's side of `project.export` takes the one entry's name from the
//! worker only when it is a plain name.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_api::worker;
use layerfs_protocol::sdk::SdkValue;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: SdkValue) -> Result<SdkValue, (String, String)> {
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

/// A worker that exports the file `f`, and names `entry`.
fn answer(mut stream: TcpStream, entry: &[u8]) -> Option<()> {
    let _ = worker::read_frame_within(&mut stream, worker::MAX_HELLO).ok()?;
    worker::write_frame(&mut stream, &worker::Hello::own().to_frame()).ok()?;
    let _ = worker::read_frame(&mut stream).ok()?;
    let mut part = b"W\0\0\0\x01f".to_vec();
    part.extend(0u64.to_be_bytes());
    part.extend(b"\0\0\0\x05hello");
    let prepare = [
        ("phase", t("prepare")),
        ("entry", SdkValue::Bytes(entry.to_vec())),
    ];
    for event in [
        SdkValue::map(prepare),
        SdkValue::map([("part", SdkValue::Bytes(part))]),
    ] {
        worker::write_frame(&mut stream, &SdkValue::map([("event", event)])).ok()?;
    }
    let value = SdkValue::map([
        ("node", t(&"01".repeat(33))),
        ("root", t(&"02".repeat(32))),
        ("files", SdkValue::Int(1)),
        ("directories", SdkValue::Int(0)),
        ("symlinks", SdkValue::Int(0)),
        ("bytes", SdkValue::Int(5)),
    ]);
    worker::write_frame(&mut stream, &SdkValue::map([("value", value)])).ok()
}

#[test]
fn an_entry_name_from_a_worker_must_be_plain() {
    let temp = std::env::temp_dir().join(format!("lfs-export-entry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    let (home, out) = (temp.join("home"), temp.join("out"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir(&out).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    home::open(&home).unwrap();
    call(&home, "store.create", SdkValue::map([("name", t("shop"))])).unwrap();
    let machine = SdkValue::map([
        ("name", t("box")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-00000000-box")),
    ]);
    write_record(&paths::machine_record(&home, "box"), &machine).unwrap();
    let store = paths::store_record(&home, "shop");
    let record = read_record(&store).unwrap().unwrap();
    write_record(&store, &home::with_field(record, "machine", t("box"))).unwrap();
    let project = SdkValue::map([("name", t("app"))]);
    write_record(&paths::project_record(&home, "shop", "app"), &project).unwrap();

    let mine = out.join("mine");
    std::fs::write(&mine, "mine").unwrap();
    let dest = out.join("dest");
    let full = mine.to_str().unwrap().as_bytes();
    let names: [&[u8]; 9] = [
        b"../mine", full, b"", b".", b"..", b"./f", b"f/", b"f\0", b"f",
    ];
    for name in names {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let record = SdkValue::map([("address", t(&address)), ("secret", t("k"))]);
        write_record(&paths::worker_record(&home, "box"), &record).unwrap();
        let sent = name.to_vec();
        // refused, the caller hangs up before the worker is done
        let worker = std::thread::spawn(move || answer(listener.accept().unwrap().0, &sent));
        let args = SdkValue::map([
            ("project", t("shop/app")),
            ("destination", t(dest.to_str().unwrap())),
        ]);
        let said = call(&home, "project.export", args);
        worker.join().unwrap();
        let shown = String::from_utf8_lossy(name);
        assert_eq!(
            std::fs::read(&mine).unwrap(),
            b"mine",
            "{shown:?}: {said:?}"
        );
        if name == b"f" {
            said.unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
            continue;
        }
        let (code, message) = said.unwrap_err();
        assert_eq!(code, "Failed", "{message}");
        assert!(message.contains("is not plain"), "{message}");
        let left = std::fs::read_dir(&out).unwrap().count();
        assert_eq!(left, 1, "{shown:?} leaves nothing beside the destination");
    }
    std::fs::remove_dir_all(&temp).unwrap();
}
