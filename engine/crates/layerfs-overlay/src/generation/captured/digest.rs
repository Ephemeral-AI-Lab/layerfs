//! Whole-content digests of files written as appends (#364).
//!
//! A regular file this Workspace creates is followed while every byte it
//! gains is an append at its current end. Until it holds `DIGEST_FLOOR`
//! bytes only its length is kept: most files stay below, and no digest of
//! them is of use. The write that takes it there reads the bytes before it
//! back from the file's rows, at most one read window, and from then on the
//! BLAKE3 state of its bytes so far is kept, about 2 KiB and no byte. A large
//! append through a held descriptor is hashed by the engine's hashing thread,
//! off the WRITE's critical path (`hashing.rs`); finishing the digest waits
//! for it. Anything else that could change its bytes ends the following for
//! good: a write at another offset, a cell change, a size that is not
//! the followed length, a second link, a removal or a failed job. When the file has no
//! open descriptor, the digest is written to `fs_digest`, pinned to the
//! content sequence of the row that holds those bytes. A content below
//! `DIGEST_FLOOR` gets none, and a file that never held a byte needs none:
//! its inode row says so, and its first write follows it. A later job that
//! changes no byte (a mode or time change at the same size) moves the pin to
//! its row; every other row write leaves it behind, so a digest is only read
//! for the row it describes.
//! The digest leaves with the last row carrying its sequence (`drop_inode`).
use super::hashing::Hashed;
use crate::namespace::recent::LocalRow;
use crate::{
    db::{integer, unsigned},
    CapturedReader, Changes, InodeKind, Overlay, OverlayResult, StatementKind, WorkspaceState,
    READ_WINDOW,
};
use std::sync::Arc;

/// No Store keeps a digest of a content below its small-file threshold (#91),
/// which is never lower than this, so none is written for one.
pub const DIGEST_FLOOR: u64 = 128 * 1024;
// The bytes of a file below the floor are one read window.
const _: () = assert!(DIGEST_FLOOR == READ_WINDOW as u64);

/// A captured file's whole-content digest and the length it describes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapturedDigest {
    pub digest: [u8; 32],
    pub length: u64,
}

/// The followed bytes of one file: their length and, once a digest of them
/// can be kept, their BLAKE3 state, which may still have windows queued for
/// the engine's hashing thread.
#[derive(Default)]
pub(crate) struct Digesting {
    hashed: Option<Arc<Hashed>>,
    length: u64,
}
/// A copy (the resumable slot, or the value a finish keeps) settles the
/// queued windows first and then follows on its own: two followed states
/// never share a hasher.
impl Clone for Digesting {
    fn clone(&self) -> Self {
        Self {
            hashed: self.hashed.as_ref().map(|hashed| Arc::new(hashed.copy())),
            length: self.length,
        }
    }
}
impl Digesting {
    /// Whether a digest row of these bytes is of any use.
    fn kept(&self) -> bool {
        kept(self.length)
    }
}
/// Whether a content of this length may have a digest row.
fn kept(length: u64) -> bool {
    length >= DIGEST_FLOOR
}
/// Whether the row is of a file that never held a byte: it has no size, no
/// shrink and nothing below it.
fn never_written(row: &LocalRow) -> bool {
    row.inode.size == 0 && row.inode.inherited_cutoff == 0 && row.epoch == 0 && row.inode.nlink == 1
}

const PUT: &str = "INSERT INTO fs_digest(inode,sequence,length,digest) VALUES(?1,?2,?3,?4)
    ON CONFLICT(inode) DO UPDATE SET sequence=excluded.sequence,length=excluded.length,
    digest=excluded.digest";
const PINNED: &str = "SELECT 1 FROM fs_digest WHERE inode=?1 AND sequence=?2 AND length=?3";
const REPIN: &str = "UPDATE fs_digest SET sequence=?2 WHERE inode=?1";
const CAPTURED: &str = "SELECT i.size,d.digest FROM fs_inode i LEFT JOIN fs_digest d
    ON d.inode=i.inode AND d.sequence=i.sequence AND d.length=i.size
    WHERE i.inode=?1 AND i.generation=?2";

impl Overlay {
    /// Before a job writes its rows: a write to an unfollowed file whose
    /// latest row still holds exactly the bytes last digested follows it
    /// again. Two cases need no unbounded kept state: the one-slot last
    /// file finished without a descriptor (a chunked SDK write), and a file
    /// that has not held a byte yet.
    pub(crate) fn resume_digest(
        &self,
        state: &WorkspaceState,
        changes: &Changes,
    ) -> OverlayResult<()> {
        let Some(write) = changes.write.as_ref() else {
            return Ok(());
        };
        let serial = integer(write.serial)?;
        if self.open.borrow().digests.rows.contains_key(&serial) {
            return Ok(());
        }
        let Some(row) = self.local_row(serial, state.active, state.installed)? else {
            return Ok(());
        };
        let slot = self
            .open
            .borrow()
            .resumable
            .rows
            .get(&())
            .filter(|(held, at, followed)| {
                *held == serial
                    && *at == row.sequence
                    && followed.length == row.inode.size
                    && followed.length == write.offset
            })
            .map(|(_, _, followed)| followed.clone());
        let resumed = match slot {
            None if write.offset == 0 && never_written(&row) => Some(Digesting::default()),
            followed => followed,
        };
        if let Some(followed) = resumed {
            self.open.borrow_mut().digests.put(serial, followed);
        }
        Ok(())
    }

    /// Before a job writes its rows: the files whose digest still describes
    /// their latest row and that this job changes without touching a byte
    /// (no write, no cell, the same size: a mode or time change). Their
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
    /// revision as their content sequence.
    pub(crate) fn follow_digests(
        &self,
        state: &WorkspaceState,
        changes: &Changes,
        carried: &[i64],
    ) -> OverlayResult<()> {
        // A file no descriptor holds is finished by this job, which then
        // waits for its windows anyway: its append is hashed here.
        let queue = match &changes.write {
            Some(write) => self.file_opens(integer(write.serial)?) != 0,
            None => false,
        };
        {
            let mut open = self.open.borrow_mut();
            if let Some((serial, _)) = &changes.cell {
                open.digests.remove(integer(*serial)?);
            }
            if let Some(write) = &changes.write {
                let key = integer(write.serial)?;
                // The running hasher is followed in place: an append extends it
                // where it is, so a window never clones its state to advance it.
                // The window is shared with the hashing thread, never copied.
                let appended = open.digests.amend(key).is_none_or(|followed| {
                    let appended = followed.length == write.offset;
                    if appended {
                        followed.length += write.data.len() as u64;
                        if let Some(hashed) = &followed.hashed {
                            hashed.append(&write.data, queue, &self.digest_worker);
                        }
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
        self.start_hashing(state, changes)?;
        let sequence = state
            .revision
            .checked_add(1)
            .ok_or(crate::OverlayError::Invalid("revision exhausted"))?;
        for serial in carried {
            self.execute(StatementKind::Inode, REPIN, &[serial, &sequence], 16)?;
            let mut open = self.open.borrow_mut();
            if let Some((held, _, followed)) = open.resumable.rows.get(&()).cloned() {
                if held == *serial {
                    open.resumable.put((), (held, sequence, followed));
                }
            }
        }
        // A file no descriptor holds is complete now.
        for inode in &changes.inodes {
            let key = integer(inode.serial)?;
            if self.file_opens(key) == 0 {
                self.finish_digest(key, sequence)?;
            }
        }
        Ok(())
    }

    /// Makes the BLAKE3 state of a followed file whose bytes this job's write
    /// took to `DIGEST_FLOOR`, or whose claimed bytes it does not store: of
    /// the bytes before the write, read back from the file's rows, and of
    /// the write. A file whose earlier bytes are no longer all its own rows
    /// (an install made them its base) is followed no more.
    fn start_hashing(&self, state: &WorkspaceState, changes: &Changes) -> OverlayResult<()> {
        let Some(write) = &changes.write else {
            return Ok(());
        };
        let serial = integer(write.serial)?;
        let due = self
            .open
            .borrow()
            .digests
            .rows
            .get(&serial)
            .is_some_and(|followed| {
                followed.hashed.is_none()
                    && (followed.length >= DIGEST_FLOOR || changes.claims.is_some())
            });
        if !due {
            return Ok(());
        }
        let mut hasher = blake3::Hasher::new();
        if write.offset != 0 {
            let (top, floor) = (state.active.0, state.installed);
            let length = u32::try_from(write.offset).unwrap_or(u32::MAX);
            let own = self
                .read_layers(write.serial, top, floor, 0, length)?
                .filter(|read| read.span.is_none() && read.references.is_empty());
            let Some(before) = own else {
                self.open.borrow_mut().digests.remove(serial);
                return Ok(());
            };
            hasher.update(&before.data);
        }
        hasher.update(&write.data);
        if let Some(followed) = self.open.borrow_mut().digests.amend(serial) {
            followed.hashed = Some(Arc::new(Hashed::from_hasher(hasher)));
        }
        Ok(())
    }

    /// Open descriptors of one serial.
    fn file_opens(&self, serial: i64) -> u64 {
        self.open
            .borrow()
            .custody
            .rows
            .get(&serial)
            .map_or(0, |refs| refs.opens)
    }

    /// The last descriptor of `serial` closed: its followed digest, if any,
    /// describes its latest row. A small file's is dropped with no statement.
    pub(crate) fn digest_closed(&self, serial: i64) -> OverlayResult<()> {
        let followed = self
            .open
            .borrow()
            .digests
            .rows
            .get(&serial)
            .map(|followed| (followed.kept(), followed.length));
        let Some((kept, length)) = followed else {
            return Ok(());
        };
        if kept {
            let state = self.state()?;
            if let Some(row) = self.local_row(serial, state.active, state.installed)? {
                // The fold of a failed capture writes a row and publishes no
                // revision: the next change of the file carries the same
                // sequence, and a digest pinned to it would describe both.
                let published = row.sequence <= state.revision;
                if published && row.inode.size == length {
                    return self.finish_digest(serial, row.sequence);
                }
            }
        }
        self.open.borrow_mut().digests.remove(serial);
        Ok(())
    }

    /// Writes the followed digest of `serial` for the row with content
    /// sequence `sequence`, if it is kept, and stops following it. The copy
    /// waits for its queued windows, so the digest covers exactly the
    /// followed bytes.
    fn finish_digest(&self, serial: i64, sequence: i64) -> OverlayResult<()> {
        let Some(followed) = self.open.borrow().digests.rows.get(&serial).cloned() else {
            return Ok(());
        };
        let digest = followed.hashed.as_ref().and_then(|hashed| hashed.digest());
        {
            let mut open = self.open.borrow_mut();
            open.digests.remove(serial);
            // A state below the floor keeps its resumable slot; a failed
            // hashing takes none, as the digest would describe no sequence.
            if followed.hashed.is_none() || digest.is_some() {
                open.resumable.put((), (serial, sequence, followed.clone()));
            }
        }
        if !followed.kept() {
            return Ok(());
        }
        // Every content this long has its state since the write that made it so.
        // Hashing failed: no digest describes the file.
        let Some(digest) = digest else {
            return Ok(());
        };
        self.execute(
            StatementKind::Inode,
            PUT,
            &[
                &serial,
                &sequence,
                &integer(followed.length)?,
                &digest.as_bytes().as_slice(),
            ],
            64,
        )?;
        Ok(())
    }

    /// The whole-content digest of each serial's captured row, when it is
    /// empty, or at least `DIGEST_FLOOR` long and its bytes were written as
    /// appends by descriptors all closed before any later change, and no
    /// descriptor is open now: BLAKE3 of exactly the captured bytes, with the
    /// row's length. At most one captured page of serials per call.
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
                // A file open now may still change: no digest describes it.
                if self.file_opens(integer(*serial)?) != 0 {
                    return Ok(None);
                }
                let rows = self.query(
                    StatementKind::Capture,
                    CAPTURED,
                    &[&integer(*serial)?, &generation],
                    16,
                    |row| Ok((unsigned(row, 0)?, row.get::<_, Option<Vec<u8>>>(1)?)),
                )?;
                Ok(rows.into_iter().next().and_then(|(length, digest)| {
                    let digest = match digest {
                        None if length == 0 => *blake3::hash(&[]).as_bytes(),
                        digest => <[u8; 32]>::try_from(digest?).ok()?,
                    };
                    Some(CapturedDigest { digest, length })
                }))
            })
            .collect()
    }
}
