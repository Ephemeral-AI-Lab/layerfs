//! Indexed directory owners, one visit's local name page and the cookies of
//! one published reply.
use crate::{BaseSource, DirectoryEntryWindow, Inode, InodeKind, KernelMount};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KernelDirectory {
    pub(crate) mount: KernelMount,
    pub(crate) owner: u64,
    pub(crate) serial: u64,
    /// The lookup owner for an inode-cached listing, else the handle.
    pub(crate) cookies: u64,
}
impl KernelDirectory {
    pub const fn mount(self) -> KernelMount {
        self.mount
    }
    pub const fn owner_id(self) -> u64 {
        self.owner
    }
    /// The kernel can replay this listing after the descriptor closes.
    pub const fn caches_listing(self) -> bool {
        self.cookies != self.owner
    }
    pub const fn serial(self) -> u64 {
        self.serial
    }
}

/// Where one enumeration request reads and what its reply shows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelDirectoryRead {
    /// The kernel offset this request resumes at.
    pub offset: u64,
    /// The name it continues after, when it continues an earlier window.
    pub after: Option<Vec<u8>>,
    /// The reply shows each entry's facts (READDIRPLUS).
    pub attributes: bool,
    /// The most names this window visits, at most `PAGE_ROWS`: a window much
    /// larger than its reply is worked out again for the next reply.
    pub names: usize,
}

/// Position immediately following the supplied kernel offset. Dot entries use
/// fixed cookies1/2; every ordinary cookie retains its own exact name boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KernelDirectoryCursor {
    Start,
    AfterDot,
    Names(Option<Vec<u8>>),
    /// The last accepted name ended this handle's unchanged listing.
    End,
    /// The offset was handed out before the handle was last listed from
    /// offset 0 over published replies. It denotes no position: the request
    /// is refused and the page lists nothing.
    Rewound,
}
impl KernelDirectoryCursor {
    pub fn after_name(&self) -> Option<&[u8]> {
        match self {
            Self::Names(Some(name)) => Some(name),
            _ => None,
        }
    }
}
/// What one read-only READDIR visit found: the open directory, the position
/// its kernel offset denotes, and one window of current local names with the
/// kinds of their local inodes. The request owns it as plain values; nothing
/// is recorded for it. Immutable names and kinds are merged outside SQL.
#[derive(Clone, Debug)]
pub struct KernelDirectoryPage {
    pub(crate) directory: KernelDirectory,
    pub(crate) cursor: KernelDirectoryCursor,
    /// The namespace and inode revision of this reading visit.
    pub(crate) revision: i64,
    /// The handle's floor as the visit's fence read it.
    pub(crate) floor: u64,
    /// The parent the directory was reached through, read only for a reply
    /// that starts before its `..` entry.
    pub(crate) parent: Option<u64>,
    /// The name this window continues after: the cursor's, or a later one.
    pub after: Option<Vec<u8>>,
    pub local: DirectoryEntryWindow,
    /// For a reply that shows facts, the latest local inode row of every
    /// listed serial that has one, ascending by serial: the listing reads an
    /// entry's kind and attributes from here, with no further SQL.
    pub local_inodes: Vec<(u64, Inode)>,
    /// For a reply that shows none, only the kind of each such row.
    pub local_kinds: Vec<(u64, InodeKind)>,
    pub(crate) attributes: Option<KernelDirectoryAttributeScope>,
    pub(crate) inline_directories: bool,
}
impl KernelDirectoryPage {
    /// A clean view can use inline child directory metadata encountered
    /// while resolving kinds. No new Store demand is allowed for it.
    pub const fn inline_directories(&self) -> bool {
        self.inline_directories
    }

    pub const fn directory(&self) -> KernelDirectory {
        self.directory
    }
    pub fn cursor(&self) -> &KernelDirectoryCursor {
        &self.cursor
    }
    pub const fn parent(&self) -> Option<u64> {
        self.parent
    }
    /// The visit's own source: the base its inherited names belong to.
    pub const fn source(&self) -> BaseSource {
        self.local.source
    }
    /// The page can intersect live overlay inode overrides.
    pub const fn attribute_scope(&self) -> Option<KernelDirectoryAttributeScope> {
        self.attributes
    }

    /// Whether this candidate's binding came straight from the immutable root.
    pub fn inherited_binding(&self, name: &[u8]) -> bool {
        [&self.local.active, &self.local.captured]
            .into_iter()
            .all(|rows| {
                rows.binary_search_by(|row| row.name.as_slice().cmp(name))
                    .is_err()
            })
    }
}
/// The exact directory, source and local revision of one listing window.
#[derive(Clone, Copy, Debug)]
pub struct KernelDirectoryAttributeScope {
    pub(crate) directory: KernelDirectory,
    pub(crate) floor: u64,
    pub(crate) root: [u8; 32],
    pub(crate) installed: i64,
    pub(crate) revision: i64,
}
/// One listed serial whose immutable attributes might have a local override.
#[derive(Clone, Debug)]
pub struct KernelDirectoryAttributeCandidate {
    pub name: Vec<u8>,
    pub serial: u64,
    pub inherited_binding: bool,
}
/// Current knowledge about an offered entry after a cold provider read.
#[derive(Debug)]
pub enum KernelDirectoryAttribute {
    Local(Inode),
    Inherited,
    Unverified,
}
/// The offsets one reply may hand out: the latest published reply of this
/// open directory that was listed after the same name, and a fresh range of
/// `PAGE_ROWS` numbers no one else holds. Neither makes an offset valid;
/// only publication of accepted names does.
///
/// An offer made at offset 0 for a handle that has published replies is a
/// rewind: it reuses none, and its publication raises the handle's floor to
/// its fresh range, which retires every earlier reply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelCookieOffer {
    pub(crate) directory: KernelDirectory,
    /// The base its names are read from.
    pub(crate) base: [u8; 32],
    pub(crate) installed: i64,
    pub(crate) revision: i64,
    pub(crate) require_current: bool,
    pub(crate) exhausted: bool,
    pub(crate) after: Vec<u8>,
    pub(crate) first: u64,
    pub(crate) published: Published,
    /// The entries this reply hands handles out for; empty for a READDIR.
    pub(crate) handled: Vec<KernelCookieEntry>,
}
/// What an offer found among the handle's published replies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Published {
    /// No reply listed after the same name.
    None,
    /// The latest reply listed after the same name: its first cookie and
    /// its names, to reuse.
    Latest(u64, Vec<Vec<u8>>),
    /// A reply listed from the start, found at offset 0: a rewind.
    Rewind,
}
impl KernelCookieOffer {
    pub const fn directory(&self) -> KernelDirectory {
        self.directory
    }
    /// The first number of the fresh range.
    pub const fn first(&self) -> u64 {
        self.first
    }
    /// Whether publishing this offer retires the handle's earlier replies.
    /// Such an offer is published even when its reply accepted no name.
    pub const fn rewinds(&self) -> bool {
        matches!(self.published, Published::Rewind)
    }
    /// The first cookie and the names of the published reply to reuse.
    pub fn existing(&self) -> Option<(u64, &[Vec<u8>])> {
        match &self.published {
            Published::Latest(first, names) => Some((*first, names.as_slice())),
            _ => None,
        }
    }
    /// The provider reached the end and the reply took its entire window.
    pub fn mark_exhausted(&mut self) {
        self.exhausted = true;
    }
    /// Publish the cookies even when an install, a mutation or an announced
    /// removal prevents handing the kernel the lookups that go with them.
    /// The publishing visit returns whether it took those references.
    pub fn require_current(&mut self) {
        self.require_current = true;
    }
    /// The entries whose handles this publication hands out, in reply order:
    /// the publishing visit takes one kernel lookup reference for each of
    /// them and records a directory's parent, so a handle the client later
    /// presents resolves without a LOOKUP of its own. Each entry is its
    /// serial, whether it is a directory or a regular file, and its name in
    /// the listing.
    pub fn adopt(&mut self, entries: impl IntoIterator<Item = (u64, bool, bool, Vec<u8>)>) {
        self.handled = entries
            .into_iter()
            .map(|(serial, directory, regular, name)| KernelCookieEntry {
                serial,
                directory,
                regular,
                name,
            })
            .collect();
    }
}
/// One entry whose handle a READDIRPLUS reply hands out.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KernelCookieEntry {
    pub serial: u64,
    /// A directory's parent and name are recorded with its reference.
    pub directory: bool,
    /// So is the name of anything else, by whether it is a regular file.
    pub regular: bool,
    pub name: Vec<u8>,
}
