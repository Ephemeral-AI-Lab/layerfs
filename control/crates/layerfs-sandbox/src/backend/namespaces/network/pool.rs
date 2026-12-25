//! The pool and slot of a Sandbox's network, chosen from what the machine's
//! network namespace already holds. Pure: the Linux side reads the facts
//! (`links`, `setup`) and these functions decide, so every rule is
//! tested on any OS.
//!
//! - The pool is one private IPv4 /16. While `lfs*` links exist in the
//!   namespace, it is the /16 their addresses are in (all must agree); with
//!   none, it is the first of [`CANDIDATES`] that overlaps no route (the
//!   default route excepted) and no address of the namespace. A pool that
//!   now overlaps another route or address is refused, naming the clash:
//!   nothing is renumbered.
//! - A slot is one /31 of the pool: the host end `.2k`, the guest `.2k+1`,
//!   the lowest `k` whose host address no `lfs*` link holds, nor a link that
//!   went while they were read. The address on the link is the allocation;
//!   the kernel frees it with the link.
use std::fmt;
use std::net::Ipv4Addr;

/// The host end's name prefix, which the firewall matches (`lfs*`).
pub const LINK_PREFIX: &str = "lfs";
/// How many hex digits of the Sandbox's id follow the prefix: 3 + 12 is
/// the kernel's 15-byte interface name limit.
pub const LINK_ID_DIGITS: usize = 12;

/// An IPv4 network: an address and a prefix length.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ipv4Net {
    pub address: Ipv4Addr,
    pub prefix: u8,
}

impl Ipv4Net {
    /// `address/prefix`, refused when `prefix` is over 32.
    pub fn new(address: Ipv4Addr, prefix: u8) -> Option<Self> {
        (prefix <= 32).then_some(Self { address, prefix })
    }

    /// `a.b.c.d/n` text.
    pub fn parse(text: &str) -> Option<Self> {
        let (address, prefix) = text.split_once('/')?;
        Self::new(address.parse().ok()?, prefix.parse().ok()?)
    }

    fn mask(prefix: u8) -> u32 {
        match prefix {
            0 => 0,
            n => u32::MAX << (32 - u32::from(n)),
        }
    }

    /// The network's first address.
    pub fn network(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.address) & Self::mask(self.prefix))
    }

    /// The same network with its host bits cleared.
    pub fn base(&self) -> Self {
        Self {
            address: self.network(),
            prefix: self.prefix,
        }
    }

    /// Whether `address` is in this network.
    pub fn contains(&self, address: Ipv4Addr) -> bool {
        let mask = Self::mask(self.prefix);
        u32::from(address) & mask == u32::from(self.address) & mask
    }

    /// Whether the two networks share an address.
    pub fn overlaps(&self, other: &Self) -> bool {
        let prefix = self.prefix.min(other.prefix);
        let mask = Self::mask(prefix);
        u32::from(self.address) & mask == u32::from(other.address) & mask
    }
}

impl fmt::Display for Ipv4Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

/// The pools tried in order when no `lfs*` link exists yet.
pub const CANDIDATES: [(Ipv4Addr, u8); 5] = [
    (Ipv4Addr::new(10, 213, 0, 0), 16),
    (Ipv4Addr::new(10, 214, 0, 0), 16),
    (Ipv4Addr::new(10, 215, 0, 0), 16),
    (Ipv4Addr::new(172, 30, 0, 0), 16),
    (Ipv4Addr::new(172, 31, 0, 0), 16),
];

/// What a network namespace holds, as the planner needs it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Facts {
    /// Each `lfs*` link: its name and its IPv4 addresses.
    pub links: Vec<(String, Vec<Ipv4Net>)>,
    /// Every other IPv4 route but the default one, as networks.
    pub routes: Vec<Ipv4Net>,
    /// Every other IPv4 address, as the network it is in.
    pub addresses: Vec<Ipv4Net>,
    /// Addresses read whose link was not among the links: gone with it, but
    /// their slots are not given out, should the kernel have left a link out
    /// of a list that changed while it was read.
    pub unlinked: Vec<Ipv4Addr>,
}

impl Facts {
    /// The facts of a namespace's IPv4 routes (each with its output link, if
    /// it has one), its addresses (each with its link) and its links (index
    /// and name), which must be read last: other Sandboxes start and end
    /// meanwhile, and a route or an address whose link is not in `links`
    /// went with that link, so it is no clash. A route that names no one
    /// link (`blackhole`, multipath) is the machine's.
    pub fn of(
        routes: &[(Ipv4Net, Option<u32>)],
        addresses: &[(u32, Ipv4Net)],
        links: &[(u32, &str)],
    ) -> Self {
        let name = |index: u32| links.iter().find(|(at, _)| *at == index).map(|(_, n)| *n);
        let foreign = |index: u32| name(index).is_some_and(|name| !is_link(name));
        let held = |index: u32| {
            (addresses.iter())
                .filter(|(at, _)| *at == index)
                .map(|(_, net)| *net)
                .collect()
        };
        Self {
            links: (links.iter())
                .filter(|(_, name)| is_link(name))
                .map(|(index, name)| ((*name).to_owned(), held(*index)))
                .collect(),
            routes: (routes.iter())
                .filter(|(net, link)| net.prefix > 0 && link.is_none_or(foreign))
                .map(|(net, _)| net.base())
                .collect(),
            addresses: (addresses.iter())
                .filter(|(index, _)| foreign(*index))
                .map(|(_, net)| net.base())
                .collect(),
            unlinked: (addresses.iter())
                .filter(|(index, _)| name(*index).is_none())
                .map(|(_, net)| net.address)
                .collect(),
        }
    }
}

/// The /16 the namespace's Sandboxes use (see the module docs).
pub fn pool(facts: &Facts) -> Result<Ipv4Net, String> {
    let mut used: Option<(Ipv4Net, &str)> = None;
    for (name, addresses) in &facts.links {
        for address in addresses {
            let pool = Ipv4Net {
                address: address.address,
                prefix: 16,
            }
            .base();
            match used {
                None => used = Some((pool, name)),
                Some((seen, _)) if seen == pool => {}
                Some((seen, other)) => {
                    return Err(format!(
                        "the Sandbox links {other} ({seen}) and {name} ({pool}) of this network \
                         namespace are in different pools, which LayerFS never makes; remove \
                         the one no Sandbox holds"
                    ))
                }
            }
        }
    }
    if let Some((pool, _)) = used {
        return match clash(&pool, facts) {
            Some(what) => Err(format!(
                "the Sandboxes' pool {pool} now overlaps {what} on this machine; LayerFS does \
                 not renumber running Sandboxes: remove that route or address, or remove the \
                 machine's Sandboxes first"
            )),
            None => Ok(pool),
        };
    }
    for (address, prefix) in CANDIDATES {
        let pool = Ipv4Net { address, prefix };
        if clash(&pool, facts).is_none() {
            return Ok(pool);
        }
    }
    let taken: Vec<String> = CANDIDATES
        .iter()
        .filter_map(|(address, prefix)| {
            let pool = Ipv4Net {
                address: *address,
                prefix: *prefix,
            };
            clash(&pool, facts).map(|what| format!("{pool} by {what}"))
        })
        .collect();
    Err(format!(
        "no private network is free for Sandboxes on this machine: {}",
        taken.join(", ")
    ))
}

/// The first route or address `pool` overlaps, in words.
fn clash(pool: &Ipv4Net, facts: &Facts) -> Option<String> {
    if let Some(route) = facts.routes.iter().find(|route| route.overlaps(pool)) {
        return Some(format!("the route {route}"));
    }
    (facts.addresses.iter())
        .find(|address| address.overlaps(pool))
        .map(|address| format!("the address {address}"))
}

/// The lowest free /31 of `pool`: its host end and guest addresses.
pub fn slot(pool: Ipv4Net, facts: &Facts) -> Result<(Ipv4Addr, Ipv4Addr), String> {
    let held: Vec<Ipv4Addr> = (facts.links.iter())
        .flat_map(|(_, addresses)| addresses.iter().map(|net| net.address))
        .chain(facts.unlinked.iter().copied())
        .collect();
    let base = u32::from(pool.network());
    let size = 1u64 << (32 - u32::from(pool.prefix));
    let mut offset = 0u64;
    while offset + 1 < size {
        let host = Ipv4Addr::from(base + offset as u32);
        if !held.contains(&host) {
            return Ok((host, Ipv4Addr::from(base + offset as u32 + 1)));
        }
        offset += 2;
    }
    Err(format!(
        "every address of the Sandboxes' pool {pool} is in use on this machine"
    ))
}

/// The host end's name for the Sandbox whose id is `id`: `lfs` and the
/// first [`LINK_ID_DIGITS`] characters of the id.
pub fn link_name(id: &str) -> String {
    let digits: String = id.chars().take(LINK_ID_DIGITS).collect();
    format!("{LINK_PREFIX}{digits}")
}

/// Whether `name` is a Sandbox host end's.
pub fn is_link(name: &str) -> bool {
    name.starts_with(LINK_PREFIX)
}

/// The line an init stage writes to its Sandbox's log when the machine
/// cannot give the Sandbox its network after the launcher checked it (the
/// pool changed or now clashes, or the link exists): the launcher then
/// answers the start `Unavailable` with the rest of the line (spec §3.2),
/// not as a stage that failed.
pub const UNAVAILABLE: &str = "LAYERFS_SANDBOX_UNAVAILABLE ";

/// The reason an init stage's log `log` gives on an [`UNAVAILABLE`] line.
pub fn unavailable_in(log: &str) -> Option<String> {
    (log.lines())
        .find_map(|line| line.strip_prefix(UNAVAILABLE))
        .map(str::to_owned)
}
