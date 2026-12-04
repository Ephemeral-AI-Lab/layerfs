//! The resolver file a Sandbox's commands see. They run in a network
//! namespace of their own, with no IPv6, so a loopback nameserver in the
//! launcher's `/etc/resolv.conf` (systemd-resolved's `127.0.0.53`, a local
//! dnsmasq) is the Sandbox's own loopback and answers nothing, and an IPv6
//! one is unreachable. Pure, so the rule is tested on any OS:
//!
//! 1. no loopback and no IPv6 `nameserver`: the launcher's file is bound as
//!    it is;
//! 2. else LayerFS writes the Sandbox a file with the launcher's `search`,
//!    `domain` and `options` lines, its IPv4 nameservers that are not this
//!    host's own and, when `127.0.0.53` is among the loopback ones, the IPv4
//!    nameservers of systemd-resolved's upstream file;
//! 3. no IPv4 nameserver left: refused, naming the file and the fix.
//!    LayerFS runs no DNS forwarder.
use std::net::{IpAddr, Ipv4Addr};

/// systemd-resolved's stub address, whose upstream servers are listed in
/// [`SYSTEMD_UPSTREAM`].
pub const SYSTEMD_STUB: &str = "127.0.0.53";
/// The file systemd-resolved lists its upstream servers in.
pub const SYSTEMD_UPSTREAM: &str = "/run/systemd/resolve/resolv.conf";
/// The launcher's resolver file.
pub const LAUNCHER: &str = "/etc/resolv.conf";

/// What the Sandbox gets at `/etc/resolv.conf`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Resolver {
    /// The launcher's file, bound read-only.
    Bind,
    /// A file LayerFS writes in the Sandbox's directory, with this text.
    Write(String),
    /// No nameserver the Sandbox can reach: the start is refused.
    Refuse(String),
}

/// A `nameserver` value as an address, its IPv6 zone (`%wlp2s0`) left out;
/// a value that is not an address (a malformed line) is none.
fn address(value: &str) -> Option<IpAddr> {
    value.split('%').next().unwrap_or(value).parse().ok()
}

/// Whether a `nameserver` value is this host's own: a loopback address
/// (`127.0.0.0/8`, `::1`, IPv4-mapped loopback) or the unspecified one
/// (`0.0.0.0`, `::`), which reaches this host too.
fn loopback(value: &str) -> bool {
    match address(value) {
        Some(IpAddr::V4(v4)) => v4.is_loopback() || v4.is_unspecified(),
        Some(IpAddr::V6(v6)) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        None => false,
    }
}

/// A `nameserver` value a Sandbox reaches: an IPv4 address that is not
/// this host's own.
fn reachable(value: &str) -> Option<Ipv4Addr> {
    match address(value) {
        Some(IpAddr::V4(v4)) if !loopback(value) => Some(v4),
        _ => None,
    }
}

/// The value of a `nameserver` line, if it is one.
fn nameserver(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    (words.next() == Some("nameserver"))
        .then(|| words.next())
        .flatten()
}

/// The resolver file for a Sandbox from the launcher's `launcher` text and,
/// when it can be read, systemd-resolved's upstream file `systemd`.
pub fn resolver_file(launcher: &str, systemd: Option<&str>) -> Resolver {
    let servers: Vec<&str> = launcher.lines().filter_map(nameserver).collect();
    let local: Vec<&str> = servers.iter().copied().filter(|s| loopback(s)).collect();
    let ipv6 = (servers.iter()).any(|s| !loopback(s) && matches!(address(s), Some(IpAddr::V6(_))));
    if local.is_empty() && !ipv6 {
        return Resolver::Bind;
    }
    let mut kept: Vec<Ipv4Addr> = Vec::new();
    let mut keep = |server: &str| {
        if let Some(v4) = reachable(server).filter(|v4| !kept.contains(v4)) {
            kept.push(v4);
        }
    };
    servers.iter().for_each(|server| keep(server));
    if local.contains(&SYSTEMD_STUB) {
        if let Some(upstream) = systemd {
            upstream.lines().filter_map(nameserver).for_each(&mut keep);
        }
    }
    if kept.is_empty() {
        let named = servers.join(", ");
        let upstream = match local.contains(&SYSTEMD_STUB) {
            true => format!(" and {SYSTEMD_UPSTREAM} lists no IPv4 server"),
            false => String::new(),
        };
        return Resolver::Refuse(format!(
            "this machine's {LAUNCHER} names no IPv4 nameserver a Sandbox reaches (it names \
             {named}){upstream}; a Sandbox has a loopback of its own, where no resolver answers, \
             and no IPv6, and LayerFS runs no DNS forwarder: make the resolver listen on an IPv4 \
             address this machine routes and name it in {LAUNCHER}, or use systemd-resolved"
        ));
    }
    let mut text = format!(
        "# written by LayerFS for this Sandbox's own network, from {LAUNCHER} with its \
         loopback and IPv6 nameservers replaced\n"
    );
    for server in &kept {
        text.push_str(&format!("nameserver {server}\n"));
    }
    for line in launcher.lines() {
        let first = line.split_whitespace().next();
        if matches!(first, Some("search" | "domain" | "options")) {
            text.push_str(line.trim());
            text.push('\n');
        }
    }
    Resolver::Write(text)
}
