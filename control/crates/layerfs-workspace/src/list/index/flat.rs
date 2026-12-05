//! Immutable ordered record keys. After the header there are N+1 little-endian
//! offsets, followed by N entries of filename, NUL, effective name. Filenames
//! cannot contain NUL; older effective names are allowed their full length.
use super::{key, Result};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_sandbox::record::WorkspaceRecord;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

const MAGIC: &[u8; 8] = b"LFSWLI01";
const HEADER: u64 = 16;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Workspace list index")
}

fn data_start(count: u64) -> io::Result<u64> {
    count
        .checked_add(1)
        .and_then(|n| n.checked_mul(8))
        .and_then(|bytes| bytes.checked_add(HEADER))
        .ok_or_else(invalid)
}

pub(super) struct Index {
    file: File,
    count: u64,
    start: u64,
    size: u64,
}

impl Index {
    pub(super) fn open(file: File, size: u64) -> io::Result<Self> {
        let mut header = [0; 16];
        file.read_exact_at(&mut header, 0)?;
        if &header[..8] != MAGIC {
            return Err(invalid());
        }
        let count = u64::from_le_bytes(header[8..].try_into().unwrap());
        let start = data_start(count)?;
        if start > size {
            return Err(invalid());
        }
        let mut tail = [0; 8];
        file.read_exact_at(&mut tail, start - 8)?;
        if u64::from_le_bytes(tail) != size {
            return Err(invalid());
        }
        Ok(Self {
            file,
            count,
            start,
            size,
        })
    }

    fn entry(&self, i: u64) -> io::Result<(String, String)> {
        let mut pair = [0; 16];
        self.file.read_exact_at(&mut pair, HEADER + 8 * i)?;
        let a = u64::from_le_bytes(pair[..8].try_into().unwrap());
        let b = u64::from_le_bytes(pair[8..].try_into().unwrap());
        if a < self.start || b <= a || b > self.size {
            return Err(invalid());
        }
        let len = usize::try_from(b - a).map_err(|_| invalid())?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(io::Error::other)?;
        bytes.resize(len, 0);
        self.file.read_exact_at(&mut bytes, a)?;
        let data = String::from_utf8(bytes).map_err(|_| invalid())?;
        let (file, key) = data.split_once('\0').ok_or_else(invalid)?;
        if Path::new(file).file_name().and_then(|n| n.to_str()) != Some(file)
            || file.starts_with('.')
            || !file.ends_with(".json")
        {
            return Err(invalid());
        }
        Ok((key.to_owned(), file.to_owned()))
    }

    pub(super) fn visit(
        &self,
        records: &Path,
        after: Option<&str>,
        visit: &mut impl FnMut(WorkspaceRecord) -> bool,
    ) -> Result<()> {
        let mut first = 0;
        if let Some(after) = after {
            let mut end = self.count;
            while first < end {
                let mid = first + (end - first) / 2;
                let (name, _) = self.entry(mid).map_err(failed)?;
                if name.as_str() <= after {
                    first = mid + 1;
                } else {
                    end = mid;
                }
            }
        }
        for i in first..self.count {
            let (name, file) = self.entry(i).map_err(failed)?;
            if let Some(record) = WorkspaceRecord::read(&records.join(file))? {
                if key(&record) != name {
                    return Err(refused(
                        "Failed",
                        "workspace.list: mount record changed during listing",
                    ));
                }
                if !visit(record) {
                    break;
                }
            }
        }
        Ok(())
    }
}

// Both streams share one newly-created file descriptor. Positioned writes
// let the offset table and variable-sized data grow in a single sorted pass.
struct At<'a> {
    file: &'a File,
    pos: u64,
}
impl Write for At<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.file.write_at(bytes, self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct Writer<'a> {
    offsets: BufWriter<At<'a>>,
    data: BufWriter<At<'a>>,
    next: u64,
}

impl<'a> Writer<'a> {
    pub(super) fn new(file: &'a File, count: u64) -> io::Result<Self> {
        let start = data_start(count)?;
        let mut offsets = BufWriter::new(At { file, pos: 0 });
        offsets.write_all(MAGIC)?;
        offsets.write_all(&count.to_le_bytes())?;
        Ok(Self {
            offsets,
            data: BufWriter::new(At { file, pos: start }),
            next: start,
        })
    }

    pub(super) fn push(&mut self, name: &str, file: &str) -> io::Result<()> {
        self.offsets.write_all(&self.next.to_le_bytes())?;
        self.data.write_all(file.as_bytes())?;
        self.data.write_all(&[0])?;
        self.data.write_all(name.as_bytes())?;
        self.next += (file.len() + 1 + name.len()) as u64;
        Ok(())
    }
    pub(super) fn finish(mut self) -> io::Result<()> {
        self.offsets.write_all(&self.next.to_le_bytes())?;
        self.offsets.flush()?;
        self.data.flush()
    }
}
