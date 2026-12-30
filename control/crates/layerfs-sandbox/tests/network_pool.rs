// The Sandbox network pool belongs to the Unix backend.
#![cfg(unix)]
use layerfs_sandbox::network::pool::{
    is_link, link_name, pool, slot, unavailable_in, Facts, Ipv4Net,
};
use std::net::Ipv4Addr;

fn net(text: &str) -> Ipv4Net {
    Ipv4Net::parse(text).unwrap()
}

#[test]
fn the_first_free_candidate_is_the_pool() {
    let facts = Facts {
        routes: vec![net("192.168.5.0/24")],
        addresses: vec![net("192.168.5.15/24")],
        ..Facts::default()
    };
    assert_eq!(pool(&facts).unwrap(), net("10.213.0.0/16"));
    // a route inside the first candidate skips it
    let facts = Facts {
        routes: vec![net("10.213.4.0/24")],
        addresses: vec![net("10.214.0.9/8")],
        ..Facts::default()
    };
    // 10.214.0.9/8 covers all of 10/8: both 10.x candidates clash
    assert_eq!(pool(&facts).unwrap(), net("172.30.0.0/16"));
}

#[test]
fn no_free_candidate_is_refused_naming_what_is_in_the_way() {
    let facts = Facts {
        routes: vec![net("10.0.0.0/8"), net("172.16.0.0/12")],
        ..Facts::default()
    };
    let error = pool(&facts).unwrap_err();
    assert!(
        error.contains("10.213.0.0/16 by the route 10.0.0.0/8"),
        "{error}"
    );
    assert!(
        error.contains("172.31.0.0/16 by the route 172.16.0.0/12"),
        "{error}"
    );
}

#[test]
fn the_pool_of_existing_links_wins_and_a_clash_is_refused() {
    let links = vec![("lfs0123456789ab".to_owned(), vec![net("172.30.0.2/31")])];
    let facts = Facts {
        links: links.clone(),
        ..Facts::default()
    };
    // 10.213/16 would be free, but the links say 172.30/16
    assert_eq!(pool(&facts).unwrap(), net("172.30.0.0/16"));
    let facts = Facts {
        links,
        routes: vec![net("172.30.128.0/17")],
        ..Facts::default()
    };
    let error = pool(&facts).unwrap_err();
    assert!(error.contains("172.30.0.0/16"), "{error}");
    assert!(error.contains("the route 172.30.128.0/17"), "{error}");
    assert!(error.contains("does not renumber"), "{error}");
}

#[test]
fn a_sandbox_that_comes_or_goes_while_the_facts_are_read_is_no_clash() {
    let links = [(1, "lo"), (2, "eth0"), (7, "lfs0123456789ab")];
    let own = (7, net("10.213.0.0/31"));
    // link 8 is another Sandbox's: its route and address were read, its link not
    let facts = Facts::of(
        &[
            (net("0.0.0.0/0"), Some(2)),
            (net("10.213.0.0/31"), Some(7)),
            (net("10.213.0.2/31"), Some(8)),
        ],
        &[own, (8, net("10.213.0.2/31"))],
        &links,
    );
    assert_eq!(pool(&facts).unwrap(), net("10.213.0.0/16"));
    let held = vec![("lfs0123456789ab".to_owned(), vec![own.1])];
    assert_eq!(facts.links, held);
    // its slot is not given out
    let next = (Ipv4Addr::new(10, 213, 0, 4), Ipv4Addr::new(10, 213, 0, 5));
    assert_eq!(slot(net("10.213.0.0/16"), &facts).unwrap(), next);
    // the same of a link that is there, or a route of no link, is a clash
    let clash = [
        Facts::of(&[(net("10.213.9.0/24"), Some(2))], &[own], &links),
        Facts::of(&[(net("10.213.9.0/24"), None)], &[own], &links),
        Facts::of(&[], &[own, (2, net("10.213.9.1/24"))], &links),
    ];
    for facts in clash {
        let error = pool(&facts).unwrap_err();
        assert!(error.contains("10.213.9.0/24"), "{error}");
    }
}

#[test]
fn links_in_two_pools_are_refused() {
    let facts = Facts {
        links: vec![
            ("lfsa".to_owned(), vec![net("10.213.0.0/31")]),
            ("lfsb".to_owned(), vec![net("10.214.0.0/31")]),
        ],
        ..Facts::default()
    };
    let error = pool(&facts).unwrap_err();
    assert!(error.contains("lfsa") && error.contains("lfsb"), "{error}");
}

#[test]
fn the_lowest_free_slot_is_taken_and_reused_once_its_link_is_gone() {
    let pool = net("10.213.0.0/16");
    let empty = Facts::default();
    let first = slot(pool, &empty).unwrap();
    assert_eq!(
        first,
        (Ipv4Addr::new(10, 213, 0, 0), Ipv4Addr::new(10, 213, 0, 1))
    );
    let two = Facts {
        links: vec![
            ("lfsa".to_owned(), vec![net("10.213.0.0/31")]),
            ("lfsb".to_owned(), vec![net("10.213.0.2/31")]),
        ],
        ..Facts::default()
    };
    assert_eq!(slot(pool, &two).unwrap().0, Ipv4Addr::new(10, 213, 0, 4));
    // the first link is gone: its slot is the lowest free one again
    let one = Facts {
        links: vec![("lfsb".to_owned(), vec![net("10.213.0.2/31")])],
        ..Facts::default()
    };
    assert_eq!(slot(pool, &one).unwrap(), first);
    // a full pool is refused
    let tiny = net("10.213.0.0/30");
    let full = Facts {
        links: vec![(
            "lfsa".to_owned(),
            vec![net("10.213.0.0/31"), net("10.213.0.2/31")],
        )],
        ..Facts::default()
    };
    assert!(slot(tiny, &full).unwrap_err().contains("in use"));
}

#[test]
fn link_names_fit_the_kernel_limit() {
    let id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    assert_eq!(link_name(id), "lfs0123456789ab");
    assert_eq!(link_name(id).len(), 15);
    assert!(is_link("lfs0123456789ab") && !is_link("eth0"));
}

#[test]
fn networks_parse_and_compare() {
    assert!(net("10.213.0.0/16").contains(Ipv4Addr::new(10, 213, 255, 1)));
    assert!(!net("10.213.0.0/16").contains(Ipv4Addr::new(10, 214, 0, 1)));
    assert!(net("0.0.0.0/0").overlaps(&net("10.0.0.0/8")));
    assert_eq!(net("192.168.5.15/24").base(), net("192.168.5.0/24"));
    assert!(Ipv4Net::parse("1.2.3.4/33").is_none());
    assert_eq!(net("10.213.0.1/31").to_string(), "10.213.0.1/31");
}

#[test]
fn an_init_stage_s_unavailable_line_is_its_reason() {
    let log = "layerfs-sandbox-helper: starting\n\
               LAYERFS_SANDBOX_UNAVAILABLE this machine's Sandbox pool is 10.214.0.0/16, \
               not 10.213.0.0/16 as when this start was checked\n\
               layerfs-sandbox-helper: choosing the Sandbox's address: …\n";
    assert_eq!(
        unavailable_in(log).as_deref(),
        Some(
            "this machine's Sandbox pool is 10.214.0.0/16, not 10.213.0.0/16 as when this \
             start was checked"
        )
    );
    // a stage that failed otherwise, or a line that only mentions it
    assert_eq!(
        unavailable_in("layerfs-sandbox-helper: pivoting: EPERM\n"),
        None
    );
    assert_eq!(unavailable_in("said LAYERFS_SANDBOX_UNAVAILABLE x\n"), None);
}
