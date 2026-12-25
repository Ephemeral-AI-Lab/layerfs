//! READDIR and READDIRPLUS over the engine's published directory cookies.
//!
//! The engine lists a directory on one implicit descriptor at kernel
//! offsets (1 for `.`, 2 for `..`, then the offsets it publishes). Cookie 0
//! opens a fresh descriptor, whose handle is the reply's `cookieverf`. A
//! listed name's client cookie is not its engine offset but the export's
//! cookie for that (directory, name), the same in every enumeration, reply
//! and install. A continuation reads on after that name whatever verifier
//! the client sends: on the latest open descriptor that published it, on a
//! fresh descriptor started after the name (also a name since removed), or
//! after the name a fresh listing finds with a forgotten cookie (see
//! [`Kernel::continuing`] for the macOS client this serves). The descriptor
//! stays claimed until the reply's cookies are recorded.
//!
//! A cookie no name has is `NFS3ERR_BAD_COOKIE`, as an engine offset a
//! rewind retired would be (this export never reads one: cookie 0 always
//! opens a fresh descriptor). The macOS client ends the reader's listing
//! there without an error; a Linux client (as read from `fs/nfs/dir.c`,
//! v6.12, not tested here) drops its cached listing and searches it again,
//! and ends the listing silently when an uncached retry at the same cookie
//! is refused too. So a cookie this export issued comes to it only for a
//! name whose entry it no longer keeps: one removed by another route or
//! two prunings ago (see [`Kernel::name_removed`]).
//!
//! One reply carries at most one engine window: exactly the names that fit
//! the client's byte budget are published. A window that listed the
//! directory's last name and every one of its entries fits the reply is the
//! directory's end, so the same reply says so; any other reply's next call
//! resumes after the last accepted cookie.
//!
//! A READDIRPLUS entry reports current overlay inode attributes when the view
//! has them. Unchanged inherited entries use the base facts. A dirty cold
//! window checks the reply prefix in a local visit after the Store reader is
//! returned, and omits optional facts and the handle of an unverified entry.
//! Each handle sent takes one kernel lookup reference when its offset is
//! first published in that same job.
use crate::{
    kernel::{read::failure, wait::wait, DirectoryClaim, Kernel, Resume},
    protocol::{
        attributes::{post_op_maybe, Identity, Status},
        handle::HANDLE_BYTES,
        xdr::{opaque_size, Writer},
    },
};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_overlay::{KernelDirectoryRead, PAGE_ROWS};
use layerfs_vfs::requests::{DirectoryFailure, DirectoryStep, DirectoryStream};
use layerfs_vfs::{KernelDirectoryEntry, ViewStat};
/// One enumeration request.
pub struct Listing {
    pub serial: u64,
    pub cookie: u64,
    pub verifier: u64,
    /// The client's byte budget for the whole reply (`maxcount`).
    pub budget: usize,
    /// READDIRPLUS: each entry also carries its attributes and handle.
    pub plus: bool,
}
/// Bytes of the reply around the entries: status, the directory's
/// `post_op_attr` (reserved present, so a reply never exceeds the client's
/// budget by it), `cookieverf`, the list terminator and the EOF flag, plus
/// the RPC reply header.
const FIXED: usize = 4 + 4 + ATTR_BYTES + 8 + 4 + 4 + 24;
/// `fattr3` in one `post_op_attr`: 21 thirty-two-bit fields.
const ATTR_BYTES: usize = 84;
/// Bytes one READDIRPLUS entry adds besides its name: the attribute that
/// follows, or its absence, and the handle that follows, or its absence.
const PLUS_ATTRIBUTES: usize = 4 + ATTR_BYTES;
const PLUS_HANDLE: usize = 4 + opaque_size(HANDLE_BYTES);
const PLUS_ABSENT: usize = 4;

struct Entries {
    out: Writer,
    used: usize,
    budget: usize,
    plus: bool,
    identity: Identity,
    count: usize,
}
impl Entries {
    /// Bytes one listed entry of this reply costs against the client's budget.
    fn size(&self, name: &[u8], attributes: bool, hand_out: bool) -> usize {
        4 + 8
            + opaque_size(name.len())
            + 8
            + if self.plus {
                (if attributes {
                    PLUS_ATTRIBUTES
                } else {
                    PLUS_ABSENT
                }) + if hand_out { PLUS_HANDLE } else { PLUS_ABSENT }
            } else {
                0
            }
    }
    /// Appends `.` or `..` when it fits the budget. Both name an object the
    /// client already holds a handle for, so neither carries attributes:
    /// their two absent optional fields are all a plus reply adds.
    fn push_dot(&mut self, fileid: u64, name: &[u8], cookie: u64) -> bool {
        let size = 4 + 8 + opaque_size(name.len()) + 8 + if self.plus { 8 } else { 0 };
        if self.used + size > self.budget {
            return false;
        }
        self.used += size;
        self.count += 1;
        self.out.bool(true).u64(fileid).opaque(name).u64(cookie);
        if self.plus {
            self.out.bool(false).bool(false);
        }
        true
    }
    /// Appends one listed name when it fits the budget, with the facts this
    /// reply says about it and, when this request publishes its offset, the
    /// handle of its serial. Answers where its cookie goes, written once the
    /// reply's names have their cookies; `None` when it does not fit, and
    /// the failure when its serial has no `fileid`.
    fn push_entry(
        &mut self,
        kernel: &Kernel,
        handles: bool,
        entry: &KernelDirectoryEntry,
    ) -> Result<Option<usize>, Status> {
        let fileid = self.identity.fileid(entry.serial)?;
        // A handle needs the entry's facts: a name whose facts this reply
        // could not say anything about is listed without either.
        let facts = entry.stat.as_ref();
        let hand_out = handles && facts.is_some();
        let size = self.size(&entry.name, facts.is_some(), hand_out);
        if self.used + size > self.budget {
            return Ok(None);
        }
        self.used += size;
        self.count += 1;
        self.out.bool(true).u64(fileid).opaque(&entry.name);
        let cookie = self.out.len();
        self.out.u64(0);
        if self.plus {
            match facts {
                Some(stat) => self.identity.post_op(&mut self.out, stat),
                None => {
                    self.out.bool(false);
                }
            }
            if hand_out {
                self.out.bool(true).opaque(&kernel.encode(entry.serial));
            } else {
                self.out.bool(false);
            }
        }
        Ok(Some(cookie))
    }
}

/// The encoded `READDIR3resok`/`READDIRPLUS3resok` body after the status,
/// or the failure status.
pub fn list(kernel: &Kernel, request: Listing) -> Result<Vec<u8>, Status> {
    // The claim keeps another enumeration's open from evicting the
    // descriptor before this reply's cookies are recorded.
    let initial_epoch = (request.cookie == 0).then(|| kernel.clean_dirs_epoch());
    let (claim, stream, scan_epoch) =
        match kernel.continuing(request.serial, request.cookie, request.verifier)? {
            Resume::At(claim, offset) => {
                let scan_epoch = if request.cookie == 0 {
                    initial_epoch
                } else {
                    kernel.match_clean_scan(request.serial, claim.handle(), offset)
                };
                let stream = prepare(kernel, &request, claim.handle(), offset)?;
                (claim, stream, scan_epoch)
            }
            Resume::After(name) => {
                let claim = kernel.open_directory(request.serial)?;
                let (services, id) = kernel.request()?;
                let stream = wait(DirectoryStream::prepare_after(
                    services,
                    kernel.mount(),
                    id,
                    request.serial,
                    claim.handle(),
                    name,
                    request.plus,
                ))
                .map_err(directory_failure)?;
                (claim, stream, None)
            }
            Resume::Search => {
                let (claim, offset) = search(kernel, request.serial, request.cookie)?;
                let stream = prepare(kernel, &request, claim.handle(), offset)?;
                (claim, stream, None)
            }
        };
    let handle = claim.handle();
    let mut entries = Entries {
        out: Writer::with_capacity(request.budget.min(64 * 1024)),
        used: FIXED,
        budget: request.budget,
        plus: request.plus,
        identity: kernel.identity(),
        count: 0,
    };
    let dots: Vec<(&str, u64, u64)> = stream.dots().collect();
    let mut dot_offset = 0;
    for (name, serial, cookie) in dots {
        if name == ".." && serial != request.serial {
            kernel.saw_directory(request.serial, serial);
        }
        let fileid = entries.identity.fileid(serial)?;
        if !entries.push_dot(fileid, name.as_bytes(), cookie) {
            return finish(entries, None, handle, false);
        }
        dot_offset = cookie;
    }
    // Handles are handed out exactly for the entries this request publishes:
    // that visit takes their kernel references, so a reused published reply
    // hands out none, and no handle is left without a reference.
    let (eof, directory) = match wait(stream.next()).map_err(directory_failure)? {
        DirectoryStep::End(_) => {
            kernel.finish_clean_scan_end(request.serial, handle, scan_epoch);
            (true, None)
        }
        DirectoryStep::Batch(mut batch) => {
            let handed_out = request.plus && batch.publishes();
            // For a dirty cold window, observe only the prefix that could fit
            // with its complete facts. A concurrent lookup may leave some
            // facts unverified, so the final bytes can be smaller.
            let prefix = if batch.needs_attributes() {
                let mut used = entries.used;
                let prefix = batch
                    .entries()
                    .take_while(|(entry, _)| {
                        let facts = entry.stat.is_some();
                        used += entries.size(&entry.name, facts, handed_out && facts);
                        used <= entries.budget
                    })
                    .count();
                wait(batch.refresh_attributes(prefix)).map_err(failure)?;
                prefix
            } else {
                usize::MAX
            };
            let mut accepted = 0;
            let mut published = Vec::new();
            let mut positions = Vec::new();
            let mut handed: Vec<(ViewStat, Vec<u8>)> = Vec::new();
            let mut listed_directories = Vec::new();
            let mut saw_apple_double = false;
            let mut last_offset = dot_offset;
            for (entry, cookie) in batch.entries().take(prefix) {
                let Some(position) = entries.push_entry(kernel, handed_out, entry)? else {
                    break;
                };
                saw_apple_double |= crate::kernel::names::apple_double(&entry.name);
                last_offset = cookie;
                if let Some(stat) = entry.stat.as_ref().filter(|_| handed_out) {
                    handed.push((stat.clone(), entry.name.to_vec()));
                } else if entry.kind == InodeKind::Directory
                    && (!request.plus || entry.stat.is_some())
                {
                    listed_directories.push(entry.serial);
                }
                accepted += 1;
                published.push((entry.name.to_vec(), cookie));
                positions.push(position);
            }
            let at_end = batch.at_end(accepted);
            if handed_out {
                batch.adopt(accepted);
            }
            let directory = batch.directory().cloned();
            // Publishing ends this reply's window even when names remain.
            drop(wait(batch.accept(accepted)).map_err(directory_failure)?);
            // Recorded before the reply is sent: the client may continue at
            // any of these cookies, on any connection, with any verifier.
            let resumable = !at_end || request.cookie > 2;
            let cookies = kernel.published_cookies(request.serial, handle, published, resumable);
            for (position, cookie) in positions.into_iter().zip(cookies) {
                entries.out.patch_u64(position, cookie);
            }
            kernel.refresh_listed_parents(request.serial, &listed_directories);
            kernel.record_clean_scan_batch(
                request.serial,
                handle,
                scan_epoch,
                saw_apple_double,
                at_end,
                last_offset,
            );
            // Each handed-out handle keeps exactly one reference, recorded
            // after the visit that took it, as a LOOKUP records its own.
            for (stat, name) in &handed {
                kernel.entry_taken(stat, request.serial, name);
            }
            (at_end, directory)
        }
    };
    // A window that read the listed directory's own row answers it: the
    // reply's `post_op_attr` is those fresh facts and no further read. An
    // inherited directory has no local row, so its window reads none.
    // Answering the facts this export last observed for it instead — what its
    // OPENDIR visit read, whenever the descriptor was opened — restarts the
    // client's `actimeo` on a snapshot that nothing ages, so a directory
    // whose facts moved on since is answered as it was then, for as long as
    // the descriptor lives. RFC 1813 makes the field optional, so such a
    // reply says nothing and the client falls back to its own timer.
    finish(entries, directory.as_ref(), handle, eof)
}

fn finish(
    entries: Entries,
    directory: Option<&ViewStat>,
    verifier: u64,
    eof: bool,
) -> Result<Vec<u8>, Status> {
    if entries.count == 0 && !eof {
        return Err(Status::TooSmall);
    }
    let mut out = Writer::with_capacity(entries.out.len() + 4 + ATTR_BYTES + 4);
    post_op_maybe(entries.identity, &mut out, directory);
    out.u64(verifier);
    out.fixed(entries.out.as_bytes());
    out.bool(false); // no further entry
    out.bool(eof);
    Ok(out.into_bytes())
}
/// The largest window at `offset`: a client's reply holds that many names.
fn window(offset: u64, attributes: bool) -> KernelDirectoryRead {
    KernelDirectoryRead {
        offset,
        after: None,
        attributes,
        names: PAGE_ROWS,
    }
}
/// The request's first reading visit at `offset` of open descriptor `handle`.
fn prepare(
    kernel: &Kernel,
    request: &Listing,
    handle: u64,
    offset: u64,
) -> Result<DirectoryStream, Status> {
    let (services, id) = kernel.request()?;
    wait(DirectoryStream::prepare(
        services,
        kernel.mount(),
        id,
        request.serial,
        handle,
        window(offset, request.plus),
    ))
    .map_err(directory_failure)
}
/// The claimed descriptor and the engine offset after the listed name of
/// `serial` whose client cookie is `cookie`, for a cookie this export no
/// longer remembers: a fresh descriptor lists the directory from its first
/// name, one engine window per visit, each published and its names given
/// their cookies, until one has `cookie` or the directory ends. No name
/// having it is `NFS3ERR_BAD_COOKIE`, and the export remembers that, so the
/// same cookie is refused again without a listing.
fn search(kernel: &Kernel, serial: u64, cookie: u64) -> Result<(DirectoryClaim<'_>, u64), Status> {
    let claim = kernel.open_directory(serial)?;
    let mut offset = 2;
    loop {
        let (services, id) = kernel.request()?;
        let stream = wait(DirectoryStream::prepare(
            services,
            kernel.mount(),
            id,
            serial,
            claim.handle(),
            window(offset, false),
        ))
        .map_err(directory_failure)?;
        let batch = match wait(stream.next()).map_err(directory_failure)? {
            DirectoryStep::End(_) => break,
            DirectoryStep::Batch(batch) => batch,
        };
        let listed: Vec<(Vec<u8>, u64)> = batch
            .entries()
            .map(|(entry, offset)| (entry.name.to_vec(), offset))
            .collect();
        let at_end = batch.at_end(listed.len());
        drop(wait(batch.accept(listed.len())).map_err(directory_failure)?);
        let offsets: Vec<u64> = listed.iter().map(|(_, offset)| *offset).collect();
        let cookies = kernel.published_cookies(serial, claim.handle(), listed, false);
        if let Some(index) = cookies.iter().position(|listed| *listed == cookie) {
            kernel.cookie_resumed(serial, cookie);
            return Ok((claim, offsets[index]));
        }
        match offsets.last() {
            Some(last) if !at_end => offset = *last,
            _ => break,
        }
    }
    kernel.cookie_refused(serial, cookie);
    Err(Status::BadCookie)
}
fn directory_failure(failure: DirectoryFailure) -> Status {
    if failure.rewound() {
        Status::BadCookie
    } else {
        self::failure(failure.reason)
    }
}
