//! Whole-content digests of files written as appends (#364).
//!
//! A regular file this Workspace creates and only appends to is followed from
//! the write that takes it to `DIGEST_FLOOR` bytes: that write reads the bytes
//! before it back from the file's rows, at most one read window, and from
//! then on the BLAKE3 state of its bytes so far is kept, about 2 KiB and no
//! byte. Anything else that could change its bytes ends the following for
//! good: a write at another offset, a cell change, a size that is not the
//! followed length, a second link, a removal or a failed job.
//!
//! Nothing tells that a file is complete: a kernel that opens without asking
//! says no close either. So a digest is taken when it is needed. A capture
//! takes that of every followed file, as the bytes of the row it seals. At
//! most `FOLLOWED_FILES` are followed at once: one more writes the digest of
//! the file that was not appended to for longest to `fs_digest` and follows
//! that one no further. Such a digest is pinned to the content sequence of
//! the row that holds those bytes. A later job that changes no byte (a mode
//! or time change at the same size) moves the pin to its row; every other row
//! write leaves it behind, so a digest is only read for the row it describes.
//! It leaves with the last row carrying its sequence (`drop_inode`). An
//! install ends the following of the files it made the base's: no Commit asks
//! for the digest of a file its base has.
use crate::{
    db::{integer, unsigned},
    CapturedReader, Changes, InodeKind, Overlay, OverlayResult, StatementKind, WorkspaceState,
    READ_WINDOW,
};

/// No Store keeps a digest of a content below its small-file threshold (#91),
/// which is never lower than this, so none is made for one.
pub const DIGEST_FLOOR: u64 = 128 * 1024;
// The bytes of a file below the floor are one read window.
const _: () = assert!(DIGEST_FLOOR == READ_WINDOW as u64);
/// Files of one Workspace followed at once, about 2 KiB each.
pub const FOLLOWED_FILES: usize = 64;

/// A captured file's whole-content digest and the length it describes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapturedDigest {
    pub digest: [u8; 32],
    pub length: u64,
}

/// The followed bytes of one file.
pub(crate) struct Digesting {
    hasher: Box<blake3::Hasher>,
    length: u64,
    /// The generation that created the file.
    born: u64,
    /// The content sequence of the last append.
    appended: i64,
    /// The digest the latest capture took and the sequence of its row.
    captured: Option<(i64, [u8; 32])>,
}
/// Whether a content of this length may have a digest row.
fn kept(length: u64) -> bool {
    length >= DIGEST_FLOOR
}

const PUT: &str = "INSERT INTO fs_digest(inode,sequence,length,digest) VALUES(?1,?2,?3,?4)
    ON CONFLICT(inode) DO UPDATE SET sequence=excluded.sequence,length=excluded.length,
    digest=excluded.digest";
const PINNED: &str = "SELECT 1 FROM fs_digest WHERE inode=?1 AND sequence=?2 AND length=?3";
const REPIN: &str = "UPDATE fs_digest SET sequence=?2 WHERE inode=?1";
const CAPTURED: &str = "SELECT i.size,i.sequence,d.digest FROM fs_inode i LEFT JOIN fs_digest d
    ON d.inode=i.inode AND d.sequence=i.sequence AND d.length=i.size
    WHERE i.inode=?1 AND i.generation=?2";

impl Overlay {
    /// Before a job writes its rows: whether its write makes the file one to
    /// follow. It appends to a file that holds less than `DIGEST_FLOOR` bytes
    /// and never shrank, and takes it there or claims bytes it does not store.
    /// That the bytes are all its own, [`Self::begin_digest`] sees as it reads
    /// them: a capture that failed leaves them in two generations.
    pub(crate) fn begins_digest(
        &self,
        state: &WorkspaceState,
        changes: &Changes,
    ) -> OverlayResult<bool> {
        let Some(write) = &changes.write else {
            return Ok(false);
        };
        let end = write.offset.saturating_add(write.data.len() as u64);
        if write.offset >= DIGEST_FLOOR || !(kept(end) || changes.claims.is_some()) {
            return Ok(false);
        }
        let serial = integer(write.serial)?;
        if self.open.borrow().digests.rows.contains_key(&serial) {
            return Ok(false);
        }
        let row = self.local_row(serial, state.active, state.installed)?;
        Ok(row.is_some_and(|row| {
            row.inode.size == write.offset && row.inode.nlink == 1 && row.epoch == 0
        }))
    }

    /// Before a job writes its rows: the files whose digest row still
    /// describes their latest row and that this job changes without touching a
    /// byte (no write, no cell, the same size: a mode or time change). Their
    /// digest moves to the job's row afterwards.
    pub(crate) fn carried_digests(
        &self,
        state: &WorkspaceState,
        changes: &Changes,
    ) -> OverlayResult<Vec<i64>> {
        if changes.write.is_some() || changes.cell.is_some() {
            return Ok(Vec::new());
        }
        let mut carried = Vec::new();
        for inode in &changes.inodes {
            if inode.kind != InodeKind::File || inode.nlink != 1 || !kept(inode.size) {
                continue;
            }
            let serial = integer(inode.serial)?;
            if self.open.borrow().digests.rows.contains_key(&serial) {
                continue;
            }
            let Some(row) = self.local_row(serial, state.active, state.installed)? else {
                continue;
            };
            if row.inode.size != inode.size {
                continue;
            }
            let pinned = self.query(
                StatementKind::Inode,
                PINNED,
                &[&serial, &row.sequence, &integer(row.inode.size)?],
                24,
                |_| Ok(()),
            )?;
            if !pinned.is_empty() {
                carried.push(serial);
            }
        }
        Ok(carried)
    }

    /// Follows the files one compound job changes, after its rows and bytes
    /// are written in the same transaction; the open state is journaled
    /// with it. `state` is the row the job read: its rows carry the next
    /// revision as their content sequence. `begins` is what
    /// [`Self::begins_digest`] said of this job.
    pub(crate) fn follow_digests(
        &self,
        state: &WorkspaceState,
        changes: &Changes,
        begins: bool,
        carried: &[i64],
    ) -> OverlayResult<()> {
        let sequence = state
            .revision
            .checked_add(1)
            .ok_or(crate::OverlayError::Invalid("revision exhausted"))?;
        {
            let mut open = self.open.borrow_mut();
            if let Some((serial, _)) = &changes.cell {
                open.digests.remove(integer(*serial)?);
            }
            if let Some(write) = &changes.write {
                let key = integer(write.serial)?;
                // The running hasher is followed in place: an append extends it
                // where it is, so a window never clones its state to advance it.
                let appended = open.digests.amend(key).is_none_or(|followed| {
                    let appended = followed.length == write.offset;
                    if appended {
                        followed.length += write.data.len() as u64;
                        followed.hasher.update(&write.data);
                        followed.appended = sequence;
                    }
                    appended
                });
                if !appended {
                    open.digests.remove(key);
                }
            }
            for inode in &changes.inodes {
                let key = integer(inode.serial)?;
                let kept = open.digests.rows.get(&key).is_some_and(|followed| {
                    inode.kind == InodeKind::File
                        && inode.nlink == 1
                        && inode.size == followed.length
                });
                if !kept {
                    open.digests.remove(key);
                }
            }
        }
        if begins {
            self.begin_digest(state, changes, sequence)?;
        }
        for serial in carried {
            self.execute(StatementKind::Inode, REPIN, &[serial, &sequence], 16)?;
        }
        Ok(())
    }

    /// Makes the BLAKE3 state of a file this job's write is the first to
    /// follow: of the bytes before the write, read back from the file's rows,
    /// and of the write. A file whose earlier bytes are not all its own rows
    /// (an install made them its base) is not followed.
    fn begin_digest(
        &self,
        state: &WorkspaceState,
        changes: &Changes,
        sequence: i64,
    ) -> OverlayResult<()> {
        let Some(write) = &changes.write else {
            return Ok(());
        };
        let length = write.offset + write.data.len() as u64;
        let whole = changes
            .inodes
            .iter()
            .find(|inode| inode.serial == write.serial && inode.nlink == 1 && inode.size == length);
        let Some(inode) = whole.filter(|_| changes.cell.is_none()) else {
            return Ok(());
        };
        let mut hasher = Box::<blake3::Hasher>::default();
        if write.offset != 0 {
            let (top, floor) = (state.active.0, state.installed);
            let before = u32::try_from(write.offset).unwrap_or(u32::MAX);
            let own = self
                .read_layers(write.serial, top, floor, 0, before)?
                .filter(|read| read.span.is_none() && read.references.is_empty());
            let Some(before) = own else {
                return Ok(());
            };
            hasher.update(&before.data);
        }
        hasher.update(&write.data);
        let full = self.open.borrow().digests.rows.len() >= FOLLOWED_FILES;
        if full {
            self.finish_oldest_digest(state)?;
        }
        self.open.borrow_mut().digests.put(
            integer(write.serial)?,
            Digesting {
                hasher,
                length,
                born: inode.born,
                appended: sequence,
                captured: None,
            },
        );
        Ok(())
    }

    /// Writes the digest of the followed file whose last append is the oldest
    /// for its latest row, and follows it no further.
    fn finish_oldest_digest(&self, state: &WorkspaceState) -> OverlayResult<()> {
        let oldest = self
            .open
            .borrow()
            .digests
            .rows
            .iter()
            .min_by_key(|(_, followed)| followed.appended)
            .map(|(serial, _)| *serial);
        let Some(serial) = oldest else {
            return Ok(());
        };
        let row = self.local_row(serial, state.active, state.installed)?;
        let taken = self
            .open
            .borrow()
            .digests
            .rows
            .get(&serial)
            .zip(row)
            // The fold of a failed capture writes a row and publishes no
            // revision: the next change of the file carries the same
            // sequence, and a digest pinned to it would describe both.
            .filter(|(followed, row)| {
                kept(followed.length)
                    && row.inode.size == followed.length
                    && row.sequence <= state.revision
            })
            .map(|(followed, row)| {
                let digest = *followed.hasher.finalize().as_bytes();
                (row.sequence, followed.length, digest)
            });
        self.open.borrow_mut().digests.remove(serial);
        if let Some((sequence, length, digest)) = taken {
            self.execute(
                StatementKind::Inode,
                PUT,
                &[&serial, &sequence, &integer(length)?, &digest.as_slice()],
                64,
            )?;
        }
        Ok(())
    }

    /// Inside the job that seals a generation, before it does: the digest of
    /// every followed file, as the bytes of its latest row. The files stay
    /// followed, for a Commit that fails.
    pub(crate) fn capture_digests(&self, state: &WorkspaceState) -> OverlayResult<()> {
        let followed: Vec<i64> = self.open.borrow().digests.rows.keys().copied().collect();
        for serial in followed {
            let row = self.local_row(serial, state.active, state.installed)?;
            if let Some(followed) = self.open.borrow_mut().digests.amend(serial) {
                followed.captured = row
                    .filter(|row| kept(row.inode.size) && row.inode.size == followed.length)
                    .map(|row| (row.sequence, *followed.hasher.finalize().as_bytes()));
            }
        }
        Ok(())
    }

    /// Inside the job that installs generation `installed`: the files it made
    /// the base's are followed no further.
    pub(crate) fn installed_digests(&self, installed: i64) {
        let mut open = self.open.borrow_mut();
        let based: Vec<i64> = open
            .digests
            .rows
            .iter()
            .filter(|(_, followed)| followed.born <= installed as u64)
            .map(|(serial, _)| *serial)
            .collect();
        for serial in based {
            open.digests.remove(serial);
        }
    }

    /// The whole-content digest of each serial's captured row, when it is
    /// empty, or at least `DIGEST_FLOOR` long and its bytes were written as
    /// appends: BLAKE3 of exactly the captured bytes, with the row's length.
    /// A file that still changes has the digest of what the capture sealed. At
    /// most one captured page of serials per call.
    pub fn captured_digests(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> OverlayResult<Vec<Option<CapturedDigest>>> {
        self.check_captured_reader(reader)?;
        if serials.len() > crate::PAGE_ROWS {
            return Err(crate::OverlayError::Invalid("captured digest window"));
        }
        let generation = reader.capture.generation.0;
        serials
            .iter()
            .map(|serial| {
                let serial = integer(*serial)?;
                let rows = self.query(
                    StatementKind::Capture,
                    CAPTURED,
                    &[&serial, &generation],
                    16,
                    |row| {
                        let digest = row.get::<_, Option<Vec<u8>>>(2)?;
                        Ok((unsigned(row, 0)?, row.get::<_, i64>(1)?, digest))
                    },
                )?;
                let open = self.open.borrow();
                let followed = open.digests.rows.get(&serial);
                let taken = followed.and_then(|followed| followed.captured);
                Ok(rows.into_iter().next().and_then(|(length, row, digest)| {
                    let taken = taken.filter(|(sequence, _)| *sequence == row);
                    let digest = match (taken, digest) {
                        (Some((_, digest)), _) => digest,
                        (None, None) if length == 0 => *blake3::hash(&[]).as_bytes(),
                        (None, digest) => <[u8; 32]>::try_from(digest?).ok()?,
                    };
                    Some(CapturedDigest { digest, length })
                }))
            })
            .collect()
    }
}
