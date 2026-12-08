//! READDIR and READDIRPLUS over the engine's published directory cookies.
//!
//! The NFS cookie is the engine's kernel offset (1 for `.`, 2 for `..`, then
//! the offsets the engine publishes) on one implicit directory descriptor,
//! named to the client by `cookieverf`. Cookie 0 opens a fresh descriptor and
//! a fresh verifier. A verifier whose descriptor was closed, or an offset a
//! rewind retired, is `NFS3ERR_BAD_COOKIE`; the client then lists again from 0.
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
    kernel::{read::failure, wait::wait, Kernel},
    protocol::{
        attributes::{post_op_maybe, Identity, Status},
        handle::HANDLE_BYTES,
        xdr::{opaque_size, Writer},
    },
};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_vfs::requests::{DirectoryFailure, DirectoryStep, DirectoryStream};
use layerfs_vfs::{KernelDirectoryBudget, KernelDirectoryEntry, ViewStat};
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
    /// handle of its serial; false when it does not fit.
    fn push_entry(
        &mut self,
        kernel: &Kernel,
        handles: bool,
        entry: &KernelDirectoryEntry,
        cookie: u64,
    ) -> bool {
        // A handle needs the entry's facts: a name whose facts this reply
        // could not say anything about is listed without either.
        let facts = entry.stat.as_ref();
        let hand_out = handles && facts.is_some();
        let size = self.size(&entry.name, facts.is_some(), hand_out);
        if self.used + size > self.budget {
            return false;
        }
        self.used += size;
        self.count += 1;
        self.out
            .bool(true)
            .u64(entry.serial)
            .opaque(&entry.name)
            .u64(cookie);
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
        true
    }
}

/// The encoded `READDIR3resok`/`READDIRPLUS3resok` body after the status,
/// or the failure status.
pub fn list(kernel: &Kernel, request: Listing) -> Result<Vec<u8>, Status> {
    let handle = if request.cookie == 0 {
        kernel.open_directory(request.serial)?
    } else {
        kernel
            .directory(request.serial, request.verifier)
            .ok_or(Status::BadCookie)?
    };
    let entry_overhead = 24
        + if request.plus {
            PLUS_ATTRIBUTES + PLUS_HANDLE
        } else {
            0
        };
    let dot_size = 4 + 8 + opaque_size(2) + 8 + if request.plus { 8 } else { 0 };
    let initial_dots = match request.cookie {
        0 => 2 * dot_size,
        1 => dot_size,
        _ => 0,
    };
    let initial_budget = KernelDirectoryBudget {
        bytes: request
            .budget
            .saturating_sub(FIXED)
            .saturating_sub(initial_dots),
        entry_overhead,
        align: 4,
    };
    let (services, id) = kernel.request()?;
    let mut stream = wait(DirectoryStream::prepare_with_budget(
        services,
        kernel.mount(),
        id,
        request.serial,
        handle,
        request.cookie,
        request.plus,
        Some(initial_budget),
    ))
    .map_err(directory_failure)?;
    let mut entries = Entries {
        out: Writer::with_capacity(request.budget.min(64 * 1024)),
        used: FIXED,
        budget: request.budget,
        plus: request.plus,
        identity: kernel.identity(),
        count: 0,
    };
    let dots: Vec<(&str, u64, u64)> = stream.dots().collect();
    for (name, serial, cookie) in dots {
        if name == ".." && serial != request.serial {
            kernel.saw_directory(request.serial, serial);
        }
        if !entries.push_dot(serial, name.as_bytes(), cookie) {
            return finish(entries, None, handle, false);
        }
    }
    stream.set_budget(KernelDirectoryBudget {
        bytes: entries.budget.saturating_sub(entries.used),
        entry_overhead,
        align: 4,
    });
    // Handles are handed out exactly for the entries this request publishes:
    // that visit takes their kernel references, so a reused published reply
    // hands out none, and no handle is left without a reference.
    let (eof, directory) = match wait(stream.next()).map_err(directory_failure)? {
        DirectoryStep::End(_) => (true, None),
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
            let mut handed: Vec<(ViewStat, Vec<u8>)> = Vec::new();
            let mut listed_directories = Vec::new();
            for (entry, cookie) in batch.entries().take(prefix) {
                if !entries.push_entry(kernel, handed_out, entry, cookie) {
                    break;
                }
                if let Some(stat) = entry.stat.as_ref().filter(|_| handed_out) {
                    handed.push((stat.clone(), entry.name.clone()));
                } else if entry.kind == InodeKind::Directory
                    && (!request.plus || entry.stat.is_some())
                {
                    listed_directories.push(entry.serial);
                }
                accepted += 1;
            }
            let at_end = batch.at_end(accepted);
            if handed_out {
                batch.adopt(accepted);
            }
            let directory = batch.directory().cloned();
            // Publishing ends this reply's window even when names remain.
            drop(wait(batch.accept(accepted)).map_err(directory_failure)?);
            kernel.refresh_listed_parents(request.serial, &listed_directories);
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
fn directory_failure(failure: DirectoryFailure) -> Status {
    if failure.rewound() {
        Status::BadCookie
    } else {
        self::failure(failure.reason)
    }
}
