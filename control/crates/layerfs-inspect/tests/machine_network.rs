//! A machine's network view joins the worker's live links with every recorded
//! Sandbox in the home before it classifies any link as leftover.
#![cfg(all(feature = "machine", unix))]

use layerfs_home::disk::{self, paths, write_entity, write_record};
use layerfs_machine::route::{read_frame_within, write_frame, MAX_HELLO, PROTOCOL};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::SandboxRecord;
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

fn record(home: &Path, name: &str, machine: &str, link: &str) {
    let record = SandboxRecord::from_record(
        name,
        SdkValue::map([
            ("name", SdkValue::text(name)),
            ("machine", SdkValue::text(machine)),
            ("network", SdkValue::text(format!("{link} 10.213.0.1/31"))),
        ]),
    );
    write_entity(&paths::sandbox_record(home, name), &record.to_record()).unwrap();
}

fn worker_report(home: &Path, names: &[&str]) -> SdkValue {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    write_record(
        &paths::worker_record(home, "vm1"),
        &SdkValue::map([
            (
                "address",
                SdkValue::text(listener.local_addr().unwrap().to_string()),
            ),
            ("secret", SdkValue::text("network-fixture-secret")),
        ]),
    )
    .unwrap();
    let links = names
        .iter()
        .map(|name| {
            SdkValue::map([
                ("link", SdkValue::text(*name)),
                ("addresses", SdkValue::List(Vec::new())),
                ("sandbox", SdkValue::Null),
            ])
        })
        .collect();
    let report = SdkValue::map([
        ("table", SdkValue::Bool(true)),
        ("forwarding", SdkValue::Bool(true)),
        ("links", SdkValue::List(links)),
    ]);
    let server = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(5);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("network worker accept: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let hello = read_frame_within(&mut socket, MAX_HELLO).unwrap().unwrap();
        assert_eq!(hello.get_text("secret"), Some("network-fixture-secret"));
        write_frame(
            &mut socket,
            &SdkValue::map([
                ("ready", SdkValue::Bool(true)),
                ("protocol", SdkValue::Int(PROTOCOL)),
            ]),
        )
        .unwrap();
        let request = read_frame_within(&mut socket, MAX_HELLO).unwrap().unwrap();
        assert_eq!(request.get_text("op"), Some(layerfs_inspect::NETWORK_OP));
        write_frame(&mut socket, &SdkValue::map([("value", report)])).unwrap();
    });
    let answer = layerfs_inspect::machine_network(home, "vm1");
    server.join().unwrap();
    answer
}

#[test]
fn machine_network_names_owners_across_the_home_and_withholds_incomplete_leftovers() {
    let home = std::env::temp_dir().join(format!("layerfs-network-{}", std::process::id()));
    disk::ensure(&home).unwrap();
    write_entity(
        &paths::machine_record(&home, "vm1"),
        &SdkValue::map([
            ("name", SdkValue::text("vm1")),
            ("platform", SdkValue::text("lima")),
        ]),
    )
    .unwrap();
    let names = ["lfs0123456789ab", "lfsba9876543210", "lfs00000000000f"];
    record(&home, "on-native", "native", names[0]);
    record(&home, "on-docker", "docker", names[1]);
    let answer = worker_report(&home, &names);
    let Some(SdkValue::List(links)) = answer.get("links") else {
        panic!("no network links: {answer:?}");
    };
    assert_eq!(links[0].get_text("sandbox"), Some("on-native"));
    assert_eq!(links[1].get_text("sandbox"), Some("on-docker"));
    assert_eq!(
        answer.get("leftovers"),
        Some(&SdkValue::List(vec![SdkValue::text(names[2])]))
    );

    record(&home, "on-vm1", "vm1", names[2]);
    let answer = worker_report(&home, &names);
    assert_eq!(answer.get("leftovers"), Some(&SdkValue::List(Vec::new())));

    let unreadable = paths::sandbox_record(&home, "unreadable");
    std::fs::create_dir_all(unreadable.parent().unwrap()).unwrap();
    std::fs::write(&unreadable, "{not json").unwrap();
    let answer = worker_report(&home, &names);
    assert_eq!(answer.get("leftovers"), Some(&SdkValue::Null));
    std::fs::remove_dir_all(home).unwrap();
}
