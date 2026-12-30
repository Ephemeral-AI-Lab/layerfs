// The Sandbox resolver runs in the Unix network backend.
#![cfg(unix)]
use layerfs_sandbox::network::resolver::{resolver_file, Resolver, LAUNCHER, SYSTEMD_UPSTREAM};

#[test]
fn a_file_without_a_loopback_nameserver_is_bound_as_it_is() {
    let docker = "# Based on host file\nnameserver 192.168.65.7\n";
    assert_eq!(resolver_file(docker, None), Resolver::Bind);
    assert_eq!(resolver_file("", None), Resolver::Bind);
}

#[test]
fn the_systemd_stub_is_replaced_by_its_upstream_and_search_and_options_kept() {
    let lima = "nameserver 127.0.0.53\noptions edns0 trust-ad\nsearch ctc\n";
    let upstream =
        "# This is /run/systemd/resolve/resolv.conf\nnameserver 192.168.5.2\nsearch ctc\n";
    let Resolver::Write(text) = resolver_file(lima, Some(upstream)) else {
        panic!("expected a written file");
    };
    let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(
        lines,
        [
            "nameserver 192.168.5.2",
            "options edns0 trust-ad",
            "search ctc"
        ]
    );
    assert!(!text.contains("127.0.0.53"));
}

#[test]
fn a_mixed_list_keeps_its_routed_servers() {
    let mixed = "nameserver 127.0.0.1\nnameserver 10.0.0.2\nnameserver ::1\ndomain example\n";
    let Resolver::Write(text) = resolver_file(mixed, None) else {
        panic!("expected a written file");
    };
    assert!(text.contains("nameserver 10.0.0.2\n"));
    assert!(text.contains("domain example\n"));
    assert!(!text.contains("127.0.0.1") && !text.contains("::1"));
}

#[test]
fn a_loopback_only_resolver_with_no_upstream_is_refused() {
    let dnsmasq = "nameserver 127.0.0.1\n";
    let Resolver::Refuse(why) = resolver_file(dnsmasq, None) else {
        panic!("expected a refusal");
    };
    assert!(why.contains("127.0.0.1"), "{why}");
    assert!(why.contains("no DNS forwarder"), "{why}");
    // the stub with no readable upstream, or an upstream of only loopback
    let stub = "nameserver 127.0.0.53\n";
    assert!(matches!(resolver_file(stub, None), Resolver::Refuse(_)));
    let Resolver::Refuse(why) = resolver_file(stub, Some("nameserver 127.0.0.1\n")) else {
        panic!("expected a refusal");
    };
    assert!(why.contains(SYSTEMD_UPSTREAM), "{why}");
    // an IPv4-mapped loopback is loopback too
    assert!(matches!(
        resolver_file("nameserver ::ffff:127.0.0.1\n", None),
        Resolver::Refuse(_)
    ));
}

#[test]
fn a_dual_stack_upstream_listing_ipv6_first_keeps_only_its_ipv4_servers() {
    // systemd's order on a dual-stack host: glibc reads only the first
    // three servers, all IPv6 here, which a Sandbox cannot reach
    let stub = "nameserver 127.0.0.53\noptions edns0 trust-ad\nsearch lan\n";
    let upstream = "nameserver fe80::1%wlp2s0\nnameserver 2001:db8::53\n\
                    nameserver 2001:db8::54\nnameserver 192.168.1.1\n";
    let Resolver::Write(text) = resolver_file(stub, Some(upstream)) else {
        panic!("expected a written file");
    };
    let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(
        lines,
        [
            "nameserver 192.168.1.1",
            "options edns0 trust-ad",
            "search lan"
        ]
    );
    // a launcher file that names IPv6 servers itself, first, with no
    // loopback one, is written too, keeping its IPv4 server
    let direct = "nameserver 2001:db8::53\nnameserver fe80::1%eth0\nnameserver 10.0.0.2\n";
    let Resolver::Write(text) = resolver_file(direct, None) else {
        panic!("expected a written file");
    };
    let servers: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("nameserver"))
        .collect();
    assert_eq!(servers, ["nameserver 10.0.0.2"]);
}

#[test]
fn an_ipv6_only_resolver_is_refused_naming_the_file() {
    let v6 = "nameserver 2001:db8::53\nnameserver fe80::1%eth0\nsearch lan\n";
    let Resolver::Refuse(why) = resolver_file(v6, None) else {
        panic!("expected a refusal");
    };
    assert!(why.contains(LAUNCHER), "{why}");
    assert!(why.contains("2001:db8::53"), "{why}");
    assert!(why.contains("IPv4"), "{why}");
    // the stub whose upstream lists only IPv6 servers
    let upstream = "nameserver 2001:db8::53\nnameserver fe80::1%wlp2s0\n";
    let Resolver::Refuse(why) = resolver_file("nameserver 127.0.0.53\n", Some(upstream)) else {
        panic!("expected a refusal");
    };
    assert!(
        why.contains(SYSTEMD_UPSTREAM) && why.contains(LAUNCHER),
        "{why}"
    );
}

#[test]
fn a_loopback_and_ipv6_mix_keeps_only_routed_ipv4_servers() {
    let mixed =
        "nameserver 127.0.0.1\nnameserver 2001:db8::53\nnameserver 0.0.0.0\nnameserver 10.0.0.2\n";
    let Resolver::Write(text) = resolver_file(mixed, None) else {
        panic!("expected a written file");
    };
    let servers: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("nameserver"))
        .collect();
    assert_eq!(servers, ["nameserver 10.0.0.2"]);
    // with no IPv4 server left it is refused
    let Resolver::Refuse(why) = resolver_file("nameserver ::1\nnameserver 2001:db8::53\n", None)
    else {
        panic!("expected a refusal");
    };
    assert!(why.contains("::1") && why.contains("2001:db8::53"), "{why}");
}
