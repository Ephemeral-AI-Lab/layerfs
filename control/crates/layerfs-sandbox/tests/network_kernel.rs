//! Exercise the real netlink encoders and readers against a private Linux kernel namespace.
#![cfg(target_os = "linux")]

use layerfs_sandbox::network::{self, pool::Ipv4Net, Routes, Wiring, PREFIX};
use nix::errno::Errno;
use nix::sched::{unshare, CloneFlags};
use std::fs::File;
use std::io::Write;
use std::net::Ipv4Addr;
use std::os::fd::AsFd;
use std::process::{Command, Stdio};

fn isolate() -> bool {
    match unshare(CloneFlags::CLONE_NEWNET) {
        Ok(()) => true,
        Err(Errno::EPERM) => {
            eprintln!("NOT_RUN: creating a private network namespace requires CAP_SYS_ADMIN");
            false
        }
        Err(error) => panic!("could not create a private network namespace: {error}"),
    }
}

#[test]
fn routing_netlink_creates_the_nested_veth_pair_and_reads_the_assigned_address() {
    if !isolate() {
        return;
    }
    let mut machine = Routes::open().unwrap();
    let link = "lfs0123456789ab";
    let host = Ipv4Addr::new(10, 213, 0, 0);
    let wiring = Wiring {
        link: link.to_owned(),
        host,
        guest: Ipv4Addr::new(10, 213, 0, 1),
        mtu: 1500,
    };
    unshare(CloneFlags::CLONE_NEWNET).unwrap();
    let guest = File::open("/proc/thread-self/ns/net").unwrap();
    network::connect(&mut machine, &wiring, guest.as_fd()).unwrap();
    let (facts, _) = machine.facts().unwrap();
    assert_eq!(
        facts.links,
        [(
            link.to_owned(),
            vec![Ipv4Net {
                address: host,
                prefix: PREFIX
            }]
        )]
    );
    network::pool::pool(&facts).unwrap();
    // the same pair under a name that is no Sandbox's is another network
    let foreign = Wiring {
        link: "foreign0".to_owned(),
        host: Ipv4Addr::new(10, 213, 9, 0),
        ..wiring
    };
    unshare(CloneFlags::CLONE_NEWNET).unwrap();
    let guest = File::open("/proc/thread-self/ns/net").unwrap();
    network::connect(&mut machine, &foreign, guest.as_fd()).unwrap();
    let (facts, _) = machine.facts().unwrap();
    let other = Ipv4Net::parse("10.213.9.0/31").unwrap();
    assert_eq!(
        (facts.routes.as_slice(), facts.addresses.as_slice()),
        (&[other][..], &[other][..])
    );
    network::pool::pool(&facts).unwrap_err();
}

fn nft(args: &[&str], input: Option<&str>) -> String {
    let mut command = Command::new("nft");
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = input {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "nft {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn firewall_installs_and_replaces_the_expected_rules_and_checks_other_tables() {
    if !isolate() {
        return;
    }
    match Command::new("nft").arg("--version").output() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("NOT_RUN: nft is needed to inspect the installed kernel rules");
            return;
        }
        outcome => assert!(outcome.unwrap().status.success()),
    }
    let pool = Ipv4Net::parse("10.213.0.0/16").unwrap();
    network::table(pool, &[7070]).unwrap();
    let table = nft(&["-nn", "list", "table", "inet", "layerfs"], None);
    let rules = |line: &str| {
        line.contains("policy accept")
            || line.contains("drop")
            || line.contains("accept")
            || line.contains("masquerade")
    };
    assert_eq!(
        table.lines().filter(|line| rules(line)).count(),
        9,
        "{table}"
    );
    assert!(
        table.contains("iifname \"lfs*\" oifname \"lfs*\" drop"),
        "{table}"
    );
    assert!(
        table.contains("iifname \"lfs*\" tcp dport 7070 drop"),
        "{table}"
    );
    assert!(
        table.contains("ip saddr 10.213.0.0/16 oifname != \"lfs*\" masquerade"),
        "{table}"
    );
    network::table(pool, &[]).unwrap();
    let renewed = nft(&["-nn", "list", "table", "inet", "layerfs"], None);
    assert_eq!(
        renewed.lines().filter(|line| rules(line)).count(),
        8,
        "{renewed}"
    );
    assert!(!renewed.contains("tcp dport"), "{renewed}");

    nft(&["-f", "-"], Some("table inet fixture {\nchain forward {\ntype filter hook forward priority 0; policy drop;\niifname \"lfs*\" drop\n}\n}\n"));
    assert!(network::forward_policy()
        .unwrap_err()
        .to_string()
        .contains("fixture"));
    nft(&["flush", "chain", "inet", "fixture", "forward"], None);
    nft(
        &[
            "add", "rule", "inet", "fixture", "forward", "iifname", "lfs*", "accept",
        ],
        None,
    );
    assert!(
        network::forward_policy().is_err(),
        "ingress alone does not admit egress"
    );
    nft(
        &[
            "add", "rule", "inet", "fixture", "forward", "oifname", "lfs*", "accept",
        ],
        None,
    );
    network::forward_policy().unwrap();
}
