//! Compact manifest mapping materialized APFSX paths to LayerFS serials and
//! stat fingerprints for fast incremental diffing.
use layerfs_os::process::{BulkEntryKind, BulkEntryRef};
use std::{
    collections::BTreeMap,
    fs::{self, Metadata},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

const MAGIC: &[u8; 8] = b"LFSAPFS1";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    File = 1,
    Dir = 2,
    Symlink = 3,
}

impl EntryKind {
    fn from_byte(b: u8) -> io::Result<Self> {
        match b {
            1 => Ok(Self::File),
            2 => Ok(Self::Dir),
            3 => Ok(Self::Symlink),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid manifest entry kind",
            )),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManifestEntry {
    pub serial: u64,
    pub kind: EntryKind,
    pub mode: u32,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
    pub apfs_ino: u64,
    pub link_target: Option<Vec<u8>>,
}

impl ManifestEntry {
    pub(crate) fn from_meta(
        serial: u64,
        kind: EntryKind,
        meta: &Metadata,
        link_target: Option<Vec<u8>>,
    ) -> Self {
        let mode_mask = match kind {
            EntryKind::Dir => 0o1777,
            EntryKind::File => 0o777,
            EntryKind::Symlink => 0o777,
        };
        Self {
            serial,
            kind,
            mode: meta.mode() & mode_mask,
            size: if kind == EntryKind::File {
                meta.size()
            } else {
                0
            },
            mtime_sec: meta.mtime(),
            mtime_nsec: u32::try_from(meta.mtime_nsec()).unwrap_or(0),
            ctime_sec: meta.ctime(),
            ctime_nsec: u32::try_from(meta.ctime_nsec()).unwrap_or(0),
            apfs_ino: meta.ino(),
            link_target,
        }
    }

    pub(crate) fn from_bulk_ref(
        serial: u64,
        entry: BulkEntryRef<'_>,
        link_target: Option<Vec<u8>>,
    ) -> Option<Self> {
        let kind = match entry.kind {
            BulkEntryKind::File => EntryKind::File,
            BulkEntryKind::Dir => EntryKind::Dir,
            BulkEntryKind::Symlink => EntryKind::Symlink,
            BulkEntryKind::Other => return None,
        };
        let mode_mask = match kind {
            EntryKind::Dir => 0o1777,
            EntryKind::File | EntryKind::Symlink => 0o777,
        };
        Some(Self {
            serial,
            kind,
            mode: entry.mode & mode_mask,
            size: if kind == EntryKind::File {
                entry.size
            } else {
                0
            },
            mtime_sec: entry.mtime_sec,
            mtime_nsec: entry.mtime_nsec,
            ctime_sec: entry.ctime_sec,
            ctime_nsec: entry.ctime_nsec,
            apfs_ino: entry.ino,
            link_target,
        })
    }

    /// Zero-allocation comparison against a borrowed `BulkEntryRef` (for non-symlinks).
    pub(crate) fn matches_bulk_ref(&self, entry: BulkEntryRef<'_>) -> bool {
        let kind = match entry.kind {
            BulkEntryKind::File => EntryKind::File,
            BulkEntryKind::Dir => EntryKind::Dir,
            BulkEntryKind::Symlink => EntryKind::Symlink,
            BulkEntryKind::Other => return false,
        };
        let mode_mask = match kind {
            EntryKind::Dir => 0o1777,
            EntryKind::File | EntryKind::Symlink => 0o777,
        };
        if self.kind != kind || self.apfs_ino != entry.ino || self.mode != (entry.mode & mode_mask)
        {
            return false;
        }
        if kind == EntryKind::Dir {
            return true;
        }
        self.size == entry.size
            && self.mtime_sec == entry.mtime_sec
            && self.mtime_nsec == entry.mtime_nsec
            && self.ctime_sec == entry.ctime_sec
            && self.ctime_nsec == entry.ctime_nsec
    }

    /// True when the on-disk stat matches this manifest fingerprint.
    /// Directories compare identity and permission bits only (Commit ignores
    /// directory mtime/ctime).
    pub(crate) fn matches_live(&self, live: &Self) -> bool {
        if self.kind != live.kind || self.apfs_ino != live.apfs_ino || self.mode != live.mode {
            return false;
        }
        if self.kind == EntryKind::Dir {
            return true;
        }
        self.size == live.size
            && self.mtime_sec == live.mtime_sec
            && self.mtime_nsec == live.mtime_nsec
            && self.ctime_sec == live.ctime_sec
            && self.ctime_nsec == live.ctime_nsec
            && self.link_target == live.link_target
    }
}

#[derive(Clone, Debug)]
pub struct Manifest {
    pub root_serial: u64,
    pub root_mode: u32,
    pub root_mtime_sec: i64,
    pub root_mtime_nsec: u32,
    pub entries: BTreeMap<Vec<u8>, ManifestEntry>,
}

impl Manifest {
    pub(crate) fn write_file(&self, path: &Path) -> io::Result<()> {
        let mut buf = Vec::with_capacity(64 + self.entries.len() * 80);
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&self.root_serial.to_le_bytes());
        buf.extend_from_slice(&self.root_mode.to_le_bytes());
        buf.extend_from_slice(&self.root_mtime_sec.to_le_bytes());
        buf.extend_from_slice(&self.root_mtime_nsec.to_le_bytes());
        let count = u64::try_from(self.entries.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many entries"))?;
        buf.extend_from_slice(&count.to_le_bytes());
        for (rel, entry) in &self.entries {
            let rel_len = u32::try_from(rel.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path too long"))?;
            buf.extend_from_slice(&rel_len.to_le_bytes());
            buf.extend_from_slice(rel);
            buf.push(entry.kind as u8);
            buf.extend_from_slice(&entry.serial.to_le_bytes());
            buf.extend_from_slice(&entry.mode.to_le_bytes());
            buf.extend_from_slice(&entry.size.to_le_bytes());
            buf.extend_from_slice(&entry.mtime_sec.to_le_bytes());
            buf.extend_from_slice(&entry.mtime_nsec.to_le_bytes());
            buf.extend_from_slice(&entry.ctime_sec.to_le_bytes());
            buf.extend_from_slice(&entry.ctime_nsec.to_le_bytes());
            buf.extend_from_slice(&entry.apfs_ino.to_le_bytes());
            match &entry.link_target {
                Some(target) => {
                    let tlen = u32::try_from(target.len()).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "target too long")
                    })?;
                    buf.extend_from_slice(&tlen.to_le_bytes());
                    buf.extend_from_slice(target);
                }
                None => buf.extend_from_slice(&u32::MAX.to_le_bytes()),
            }
        }
        let mut file = fs::File::create(path)?;
        file.write_all(&buf)?;
        Ok(())
    }

    pub(crate) fn read_file(path: &Path) -> io::Result<Self> {
        let mut raw = Vec::new();
        fs::File::open(path)?.read_to_end(&mut raw)?;
        let mut cur = raw.as_slice();
        let magic = take(&mut cur, 8)?;
        if magic != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad manifest magic",
            ));
        }
        let root_serial = read_u64(&mut cur)?;
        let root_mode = read_u32(&mut cur)?;
        let root_mtime_sec = read_i64(&mut cur)?;
        let root_mtime_nsec = read_u32(&mut cur)?;
        let count = usize::try_from(read_u64(&mut cur)?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "count overflow"))?;
        let mut entries = BTreeMap::new();
        for _ in 0..count {
            let rel_len = read_u32(&mut cur)? as usize;
            let rel = take(&mut cur, rel_len)?.to_vec();
            let kind = EntryKind::from_byte(take(&mut cur, 1)?[0])?;
            let serial = read_u64(&mut cur)?;
            let mode = read_u32(&mut cur)?;
            let size = read_u64(&mut cur)?;
            let mtime_sec = read_i64(&mut cur)?;
            let mtime_nsec = read_u32(&mut cur)?;
            let ctime_sec = read_i64(&mut cur)?;
            let ctime_nsec = read_u32(&mut cur)?;
            let apfs_ino = read_u64(&mut cur)?;
            let tlen = read_u32(&mut cur)?;
            let link_target = if tlen == u32::MAX {
                None
            } else {
                Some(take(&mut cur, tlen as usize)?.to_vec())
            };
            entries.insert(
                rel,
                ManifestEntry {
                    serial,
                    kind,
                    mode,
                    size,
                    mtime_sec,
                    mtime_nsec,
                    ctime_sec,
                    ctime_nsec,
                    apfs_ino,
                    link_target,
                },
            );
        }
        if !cur.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing manifest bytes",
            ));
        }
        Ok(Self {
            root_serial,
            root_mode,
            root_mtime_sec,
            root_mtime_nsec,
            entries,
        })
    }
}

fn take<'a>(cur: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    if cur.len() < n {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated manifest",
        ));
    }
    let (head, tail) = cur.split_at(n);
    *cur = tail;
    Ok(head)
}

fn read_u32(cur: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_le_bytes(take(cur, 4)?.try_into().unwrap()))
}

fn read_u64(cur: &mut &[u8]) -> io::Result<u64> {
    Ok(u64::from_le_bytes(take(cur, 8)?.try_into().unwrap()))
}

fn read_i64(cur: &mut &[u8]) -> io::Result<i64> {
    Ok(i64::from_le_bytes(take(cur, 8)?.try_into().unwrap()))
}
