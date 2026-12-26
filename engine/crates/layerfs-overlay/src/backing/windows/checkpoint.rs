//! A private, explicit export of one quiescent WinFsp generation.
//! The controller owns the file and the dispatcher guard. A database job
//! transfers only one bounded batch, with all artifact I/O outside the job.
use super::{Error, Generation, Overlay, Result, WorkspaceState, REVISION_WRITE};
use rusqlite::types::{Value, ValueRef};
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom, Write},
};

const MAGIC: &[u8; 8] = b"LFSWCP01";
const BAD: Error = Error::Invalid("invalid Windows checkpoint");
const BATCH: usize = 256 * 1024;
const LIMIT: usize = 128;
// The largest single cell in the schema is a Windows security descriptor.
const BLOB: usize = 65536;

// Table, ascending cursor columns, row width, zero-based generation column.
// Names, SQL and columns are never taken from the file.
const TABLES: [(&str, &str, usize, usize); 7] = [
    ("fs_inode", "inode", 16, 1),
    ("fs_entry", "parent,name", 5, 2),
    ("fs_data", "inode,cell_offset", 7, 2),
    ("fs_truncate", "inode,depth", 5, 1),
    ("fs_data_ref", "inode,file_offset", 7, 0),
    ("win_acl", "inode", 3, 1),
    ("win_flags", "inode", 3, 1),
];

fn hasher(authority: &[u8; 32]) -> blake3::Hasher {
    let key = blake3::derive_key("LayerFS WinFsp checkpoint v1", authority);
    blake3::Hasher::new_keyed(&key)
}

fn stable(db: &Overlay) -> Result<WorkspaceState> {
    let state = db.live()?;
    if state.captured.is_some()
        || state.consolidating.is_some()
        || state.base_readers != 0
        || db.quarantined.get()
        || db.recovery.borrow().as_ref().is_none_or(|r| r.invalid)
    {
        return Err(Error::Stale);
    }
    Ok(state)
}

fn checked_counts(state: WorkspaceState, counts: [u64; 2]) -> Result<()> {
    if counts != [state.dirty_inodes, state.dirty_directory_entries] {
        return Err(Error::Invalid("Windows checkpoint row count"));
    }
    Ok(())
}

pub struct WindowsExport {
    state: WorkspaceState,
    table: usize,
    key: Vec<Value>,
    counts: [u64; 2],
    bytes: Vec<u8>,
    digest: blake3::Hasher,
}

impl WindowsExport {
    pub fn begin(db: &Overlay, context: &[u8], authority: &[u8; 32]) -> Result<Self> {
        let state = stable(db)?;
        let mut bytes = prefix(context)?;
        bytes.extend(state.base_root);
        for v in [
            state.active.number() as u64,
            state.installed as u64,
            state.revision as u64,
            state.dirty_inodes,
            state.dirty_directory_entries,
        ] {
            bytes.extend(v.to_le_bytes());
        }
        Ok(Self {
            state,
            table: 0,
            key: Vec::new(),
            counts: [0; 2],
            bytes,
            digest: hasher(authority),
        })
    }

    /// No OFFSET scans. Continue after the last key, within the same generation.
    pub fn read_batch(mut self, db: &Overlay) -> Result<Self> {
        if stable(db)? != self.state || self.table >= TABLES.len() {
            return Err(Error::Stale);
        }
        let (table, order, width, _) = TABLES[self.table];
        let mut sql = format!("SELECT * FROM {table} WHERE generation=?");
        let mut args = vec![Value::Integer(self.state.active.number())];
        if !self.key.is_empty() {
            let places = vec!["?"; self.key.len()].join(",");
            sql.push_str(&format!(" AND ({order})>({places})"));
            args.append(&mut self.key);
        }
        sql.push_str(&format!(" ORDER BY {order} LIMIT {LIMIT}"));
        let mut stmt = db.connection.prepare_cached(&sql)?;
        if stmt.column_count() != width {
            return Err(BAD);
        }
        let indices = order
            .split(',')
            .map(|name| stmt.column_index(name))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        let mut n = 0;
        while let Some(row) = rows.next()? {
            self.bytes.push(self.table as u8 + 1);
            for i in 0..width {
                match row.get_ref(i)? {
                    ValueRef::Null => self.bytes.push(0),
                    ValueRef::Integer(x) => {
                        self.bytes.push(1);
                        self.bytes.extend(x.to_le_bytes())
                    }
                    ValueRef::Blob(b) if b.len() <= BLOB => {
                        self.bytes.push(2);
                        self.bytes.extend((b.len() as u32).to_le_bytes());
                        self.bytes.extend_from_slice(b);
                    }
                    _ => return Err(BAD),
                }
            }
            n += 1;
            if self.table < 2 {
                self.counts[self.table] += 1;
            }
            if self.bytes.len() >= BATCH || n == LIMIT {
                for &i in &indices {
                    self.key.push(row.get(i)?);
                }
                return Ok(self);
            }
        }
        self.table += 1;
        if self.table == TABLES.len() {
            checked_counts(self.state, self.counts)?;
            self.bytes.push(0);
        }
        Ok(self)
    }

    pub fn write_batch(&mut self, file: &mut File) -> Result<bool> {
        file.write_all(&self.bytes)?;
        self.digest.update(&self.bytes);
        self.bytes.clear();
        let done = self.table == TABLES.len();
        if done {
            file.write_all(self.digest.finalize().as_bytes())?;
        }
        Ok(done)
    }
}

fn prefix(context: &[u8]) -> Result<Vec<u8>> {
    if context.is_empty() || context.len() > 65536 {
        return Err(BAD);
    }
    let mut bytes = MAGIC.to_vec();
    bytes.extend((context.len() as u32).to_le_bytes());
    bytes.extend_from_slice(context);
    Ok(bytes)
}

fn fixed<const N: usize>(file: &mut impl Read) -> Result<[u8; N]> {
    let mut b = [0; N];
    file.read_exact(&mut b)?;
    Ok(b)
}
fn length(file: &mut impl Read) -> Result<usize> {
    let len = u32::from_le_bytes(fixed(file)?) as usize;
    if len > BLOB {
        return Err(BAD);
    }
    Ok(len)
}
fn int(file: &mut impl Read) -> Result<i64> {
    let x = i64::from_le_bytes(fixed(file)?);
    if x < 0 {
        return Err(BAD);
    }
    Ok(x)
}

// Bind the bytes decoded to the bytes authenticated before opening the
// Store, even if a previously mapped view can still change the file.
struct VerifiedBody {
    input: std::io::Take<File>,
    digest: blake3::Hasher,
    expected: blake3::Hash,
}

impl Read for VerifiedBody {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.input.read(buffer)?;
        self.digest.update(&buffer[..count]);
        Ok(count)
    }
}

pub struct WindowsImport {
    file: BufReader<VerifiedBody>,
    root: [u8; 32],
    active: i64,
    installed: i64,
    revision: i64,
    dirty: [u64; 2],
    counts: [u64; 2],
    rows: Vec<(usize, Vec<Value>)>,
    done: bool,
}

impl WindowsImport {
    /// Locator only. Authorize no mutation with this unauthenticated hint.
    pub fn context(mut file: File) -> Result<Vec<u8>> {
        if &fixed::<8>(&mut file)? != MAGIC {
            return Err(BAD);
        }
        let mut bytes = vec![0; length(&mut file)?];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    /// The same non-writable, non-replaceable handle covers the MAC and decode.
    pub fn open(mut file: File, context: &[u8], authority: &[u8; 32]) -> Result<Self> {
        let n = file.metadata()?.len().checked_sub(32).ok_or(BAD)?;
        let mut digest = hasher(authority);
        let mut buffer = vec![0; BATCH];
        let mut body = Read::by_ref(&mut file).take(n);
        loop {
            let read = body.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            digest.update(&buffer[..read]);
        }
        if body.limit() != 0 || digest.finalize() != blake3::Hash::from(fixed::<32>(&mut file)?) {
            return Err(Error::Invalid("Windows checkpoint authentication failed"));
        }
        file.seek(SeekFrom::Start(0))?;
        let mut file = BufReader::new(VerifiedBody {
            input: file.take(n),
            digest: hasher(authority),
            expected: digest.finalize(),
        });
        let expected = prefix(context)?;
        file.read_exact(&mut buffer[..expected.len()])?;
        if buffer[..expected.len()] != expected {
            return Err(Error::Stale);
        }
        let root = fixed(&mut file)?;
        let active = int(&mut file)?;
        let installed = int(&mut file)?;
        if active <= installed {
            return Err(BAD);
        }
        let revision = int(&mut file)?;
        let dirty = [int(&mut file)? as u64, int(&mut file)? as u64];
        Ok(Self {
            file,
            root,
            active,
            installed,
            revision,
            dirty,
            counts: [0; 2],
            rows: Vec::new(),
            done: false,
        })
    }

    pub fn read_batch(&mut self) -> Result<bool> {
        if !self.rows.is_empty() {
            return Err(BAD);
        }
        if self.done {
            return Ok(false);
        }
        let mut bytes = 0;
        while self.rows.len() < LIMIT && bytes < BATCH {
            let [tag] = fixed(&mut self.file)?;
            if tag == 0 {
                if self.file.read(&mut [0])? != 0 || self.counts != self.dirty {
                    return Err(BAD);
                }
                let body = self.file.get_ref();
                if body.input.limit() != 0 || body.digest.finalize() != body.expected {
                    return Err(Error::Invalid("Windows checkpoint changed during import"));
                }
                self.done = true;
                break;
            }
            let index = usize::from(tag - 1);
            let (_, _, width, generation) = *TABLES.get(index).ok_or(BAD)?;
            let mut cols = Vec::with_capacity(width);
            for _ in 0..width {
                cols.push(match fixed::<1>(&mut self.file)?[0] {
                    0 => Value::Null,
                    1 => Value::Integer(i64::from_le_bytes(fixed(&mut self.file)?)),
                    2 => {
                        let mut value = vec![0; length(&mut self.file)?];
                        self.file.read_exact(&mut value)?;
                        bytes += value.len();
                        Value::Blob(value)
                    }
                    _ => return Err(BAD),
                });
            }
            if cols[generation] != Value::Integer(self.active) {
                return Err(BAD);
            }
            if index < 2 {
                self.counts[index] += 1
            }
            self.rows.push((index, cols));
        }
        Ok(!self.rows.is_empty())
    }

    fn fresh(&self, db: &Overlay) -> Result<WorkspaceState> {
        let state = db.live()?;
        if state.revision != 0 || db.recovery.borrow().is_some() {
            return Err(Error::Stale);
        }
        if self.root != state.base_root {
            return Err(Error::Invalid("Branch base changed since checkpoint"));
        }
        Ok(state)
    }

    /// A partial import belongs only to this unpublished, freshly bound host.
    pub fn install_batch(mut self, db: &Overlay) -> Result<Self> {
        self.fresh(db)?;
        let tx = db.connection.unchecked_transaction()?;
        for (index, cols) in self.rows.drain(..) {
            let (table, _, width, _) = TABLES[index];
            let sql = format!(
                "INSERT INTO {table} VALUES ({})",
                vec!["?"; width].join(",")
            );
            tx.prepare_cached(&sql)?
                .execute(rusqlite::params_from_iter(cols))?;
        }
        tx.commit()?;
        Ok(self)
    }

    pub fn finish(self, db: &Overlay, lease: File) -> Result<()> {
        let mut state = self.fresh(db)?;
        if !self.done || !self.rows.is_empty() {
            return Err(BAD);
        }
        state.active = Generation(self.active);
        state.installed = self.installed;
        state.revision = self.revision;
        [state.dirty_inodes, state.dirty_directory_entries] = self.dirty;
        checked_counts(state, self.counts)?;
        if db.connection.execute(REVISION_WRITE, [state.revision, 0])? != 1 {
            return Err(Error::Stale);
        }
        db.workspace.set(Some(state));
        db.touched.borrow_mut().restored();
        db.pieces_seen.set(true);
        db.windows_attach(lease)
    }
}
