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

    fn from_bulk(kind: BulkEntryKind) -> Option<Self> {
        match kind {
            BulkEntryKind::File => Some(Self::File),
            BulkEntryKind::Dir => Some(Self::Dir),
            BulkEntryKind::Symlink => Some(Self::Symlink),
            BulkEntryKind::Other => None,
        }
    }

    const fn mode_mask(self) -> u32 {
        match self {
            Self::Dir => 0o1777,
            Self::File | Self::Symlink => 0o777,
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
        Self {
            serial,
            kind,
            mode: meta.mode() & kind.mode_mask(),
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
        let kind = EntryKind::from_bulk(entry.kind)?;
        Some(Self {
            serial,
            kind,
            mode: entry.mode & kind.mode_mask(),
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

    fn matches_fields(
        &self,
        kind: EntryKind,
        ino: u64,
        mode: u32,
        size: u64,
        times: (i64, u32, i64, u32),
    ) -> bool {
        if self.kind != kind || self.apfs_ino != ino || self.mode != mode {
            return false;
        }
        kind == EntryKind::Dir
            || (
                self.size,
                self.mtime_sec,
                self.mtime_nsec,
                self.ctime_sec,
                self.ctime_nsec,
            ) == (size, times.0, times.1, times.2, times.3)
    }

    /// Zero-allocation comparison against a borrowed `BulkEntryRef` (for non-symlinks).
    pub(crate) fn matches_bulk_ref(&self, entry: BulkEntryRef<'_>) -> bool {
        let Some(kind) = EntryKind::from_bulk(entry.kind) else {
            return false;
        };
        self.matches_fields(
            kind,
            entry.ino,
            entry.mode & kind.mode_mask(),
            entry.size,
            (
                entry.mtime_sec,
                entry.mtime_nsec,
                entry.ctime_sec,
                entry.ctime_nsec,
            ),
        )
    }

    /// True when the on-disk stat matches this manifest fingerprint.
    pub(crate) fn matches_live(&self, live: &Self) -> bool {
        self.matches_fields(
            live.kind,
            live.apfs_ino,
            live.mode,
            live.size,
            (
                live.mtime_sec,
                live.mtime_nsec,
                live.ctime_sec,
                live.ctime_nsec,
            ),
        ) && (self.kind == EntryKind::Dir || self.link_target == live.link_target)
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
        for (rel, e) in &self.entries {
            put_bytes(&mut buf, rel, "path too long")?;
            buf.push(e.kind as u8);
            buf.extend_from_slice(&e.serial.to_le_bytes());
            buf.extend_from_slice(&e.mode.to_le_bytes());
            buf.extend_from_slice(&e.size.to_le_bytes());
            buf.extend_from_slice(&e.mtime_sec.to_le_bytes());
            buf.extend_from_slice(&e.mtime_nsec.to_le_bytes());
            buf.extend_from_slice(&e.ctime_sec.to_le_bytes());
            buf.extend_from_slice(&e.ctime_nsec.to_le_bytes());
            buf.extend_from_slice(&e.apfs_ino.to_le_bytes());
            match &e.link_target {
                Some(t) => put_bytes(&mut buf, t, "target too long")?,
                None => buf.extend_from_slice(&u32::MAX.to_le_bytes()),
            }
        }
        fs::File::create(path)?.write_all(&buf)
    }

    pub(crate) fn read_file(path: &Path) -> io::Result<Self> {
        let mut raw = Vec::new();
        fs::File::open(path)?.read_to_end(&mut raw)?;
        let mut cur = raw.as_slice();
        if take(&mut cur, 8)? != MAGIC {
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
            let link_target = (tlen != u32::MAX)
                .then(|| take(&mut cur, tlen as usize).map(<[u8]>::to_vec))
                .transpose()?;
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

fn put_bytes(buf: &mut Vec<u8>, bytes: &[u8], msg: &str) -> io::Result<()> {
    let len =
        u32::try_from(bytes.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(bytes);
    Ok(())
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
