//! An immutable index beside the mount records. A rename publishes its
//! complete offset table and key bytes. The seal identifies both
//! the source directory and the exact index file, so a replaced, truncated or
//! stale cache cannot describe an empty page. Writers never maintain it.
use super::{flat::Index, sort::Sort};
use layerfs_home::disk::{read_record, write_record};
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_protocol::sdk::SdkValue;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const INDEX: &str = "workspace-list.index";
const SEAL: &str = "workspace-list.seal";
const TEMP: &str = ".workspace-list.build";

fn stamp(m: &Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec()
    )
}

fn later(file: &Metadata, dir: &Metadata) -> bool {
    let time = (file.mtime(), file.mtime_nsec());
    time > (dir.mtime(), dir.mtime_nsec()) && time > (dir.ctime(), dir.ctime_nsec())
}

fn seal(dir: &Metadata, file: &Metadata) -> SdkValue {
    SdkValue::List(vec![
        SdkValue::text(stamp(dir)),
        SdkValue::text(stamp(file)),
    ])
}

pub(super) fn open(dir: &Path, source: &Metadata) -> Option<Index> {
    let path = dir.join(INDEX);
    let proof = dir.join(SEAL);
    // A damaged sidecar may be a directory, symlink or FIFO. Classify both
    // before opening either: even read-only open can block on a FIFO.
    if !fs::symlink_metadata(&path).ok()?.is_file() || !fs::symlink_metadata(&proof).ok()?.is_file()
    {
        return None;
    }
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || !later(&meta, source)
        || read_record(&proof).ok().flatten()? != seal(source, &meta)
    {
        return None;
    }
    Index::open(file, meta.len()).ok()
}

pub(super) struct Builder {
    sort: Sort,
    file: File,
    count: u64,
    temp: PathBuf,
    // Only builders share this lock. Mounts and unmounts continue during
    // reconstruction when the start cut is strictly after the source tick.
    _builder: EntityLock,
    // An equal start tick is ambiguous: exclude concurrent mount publication
    // while reading this one inventory, or just return the bounded scanned page.
    _sandbox: Option<EntityLock>,
}

impl Builder {
    pub(super) fn start(dir: &Path, source: &Metadata) -> Option<Self> {
        let lock = entity::take(
            &dir.join(".workspace-list.lock"),
            Duration::ZERO,
            "list index in use",
        )
        .ok()?;
        let temp = dir.join(TEMP);
        for name in [TEMP, ".workspace-list.build-journal"] {
            match fs::remove_file(dir.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return None,
                _ => {}
            }
        }
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)
            .ok()?;
        let sandbox = if later(&file.metadata().ok()?, source) {
            None
        } else {
            Some(
                entity::take(
                    &dir.join("lock"),
                    Duration::ZERO,
                    "Workspace records in use",
                )
                .ok()?,
            )
        };
        Some(Self {
            sort: Sort::new(),
            file,
            count: 0,
            temp,
            _builder: lock,
            _sandbox: sandbox,
        })
    }

    pub(super) fn insert(&mut self, name: &str, file: &str) -> rusqlite::Result<()> {
        self.sort.insert(name, file)?;
        self.count += 1;
        Ok(())
    }

    pub(super) fn finish(self, dir: &Path, source: &Metadata) {
        let Self {
            sort,
            file,
            count,
            temp,
            _builder,
            _sandbox,
        } = self;
        if sort.write(&file, count).is_err() {
            return;
        }
        drop(file);
        if !fs::metadata(dir.join("workspace")).is_ok_and(|now| stamp(&now) == stamp(source)) {
            return;
        }
        let path = dir.join(INDEX);
        if fs::rename(temp, &path).is_ok() {
            if let Ok(file) = fs::metadata(path) {
                let _ = write_record(&dir.join(SEAL), &seal(source, &file));
            }
        }
    }
}
