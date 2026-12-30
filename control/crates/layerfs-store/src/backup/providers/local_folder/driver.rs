//! Files under `root/objects/<name>`, metadata under `root/metadata/<name>`.
//! An upload writes the data, then the metadata, each to a `.uploading`
//! sibling renamed into place; a failed or stopped upload removes its own
//! sibling, so the name takes the next upload (layerfs-project#224 A2).
use crate::backup::bucket::driver::{
    check_metadata, check_name, open_span, Driver, Listed, Metadata, Span, Stat, UploadCheck,
};
use crate::backup::bucket::error::{local, RemoteError};
use crate::backup::bucket::limits::Limits;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// A folder remote with configurable limits (to exercise pieces).
#[derive(Debug)]
pub struct LocalFolder {
    root: PathBuf,
    limits: Limits,
}

impl LocalFolder {
    /// A remote over the existing directory `root`.
    pub fn new(root: &Path, limits: Limits) -> Result<Self, RemoteError> {
        limits.validate()?;
        if !root.is_dir() {
            return Err(RemoteError::Invalid(format!(
                "{} is not a directory",
                root.display()
            )));
        }
        Ok(Self {
            root: root.to_owned(),
            limits,
        })
    }

    fn paths(&self, name: &str) -> Result<(PathBuf, PathBuf), RemoteError> {
        check_name(name)?;
        Ok((
            self.root.join("objects").join(name),
            self.root.join("metadata").join(name),
        ))
    }
}

/// A file's last change, in milliseconds since the Unix epoch.
fn modified(found: &fs::Metadata) -> Option<u64> {
    let since = found
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(since.as_millis()).ok()
}

/// The metadata kept at `meta`; none when absent.
fn read_metadata(meta: &Path) -> Result<Metadata, RemoteError> {
    let text = match fs::read_to_string(meta) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(local("read metadata", error)),
    };
    Ok(text
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect())
}

/// A writer that reports what it writes to the thread's transfer progress.
struct Counted<'a>(&'a mut File);

impl Write for Counted<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.0.write(bytes)?;
        crate::backup::bucket::progress::add(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Writes `fill` to `path` through a `.uploading` sibling claimed once. A
/// fill or rename that fails removes the claim; a claim that cannot be
/// removed is reported with the failure.
fn replace(path: &Path, fill: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let mut staging = path.as_os_str().to_owned();
    staging.push(".uploading");
    let staging = PathBuf::from(staging);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)?;
    let filled = fill(&mut file);
    drop(file);
    let error = match filled.and_then(|()| fs::rename(&staging, path)) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    match fs::remove_file(&staging) {
        Ok(()) => Err(error),
        Err(removal) => Err(io::Error::other(format!(
            "{error}; its claim {} stays: {removal}",
            staging.display()
        ))),
    }
}

impl crate::backup::bucket::driver::sealed::Sealed for LocalFolder {
    fn put(
        &self,
        name: &str,
        path: &Path,
        span: Option<Span>,
        metadata: &Metadata,
        expected: Option<(u64, [u8; 32])>,
    ) -> Result<(), RemoteError> {
        crate::backup::bucket::progress::check_stop()?;
        let (data, meta) = self.paths(name)?;
        check_metadata(metadata)?;
        let (mut source, span) = open_span(path, span)?;
        let mut check = UploadCheck::new(span, expected)?;
        if span.length > self.limits.max_file {
            return Err(RemoteError::TooLarge {
                bytes: span.length,
                max: self.limits.max_file,
            });
        }
        source
            .seek(SeekFrom::Start(span.offset))
            .map_err(|e| local("seek", e))?;
        let text = metadata.iter().fold(String::new(), |mut text, (k, v)| {
            text.push_str(&format!("{k}={v}\n"));
            text
        });
        replace(&data, |file| {
            let mut buffer = [0u8; 256 * 1024];
            let mut left = span.length;
            let mut dest = Counted(file);
            let mut meter = crate::backup::bucket::progress::StopMeter::new();
            while left > 0 {
                let want = left.min(buffer.len() as u64) as usize;
                let n = source.read(&mut buffer[..want])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "source shrank",
                    ));
                }
                if let Some(check) = &mut check {
                    check
                        .update(&buffer[..n])
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                }
                dest.write_all(&buffer[..n])?;
                if meter.advance(n as u64).is_err() {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
                }
                left -= n as u64;
            }
            Ok(())
        })
        .map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted && crate::backup::bucket::progress::stopped()
            {
                RemoteError::Stopped
            } else {
                if let Some(error) = e
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<RemoteError>())
                {
                    return error.clone();
                }
                local("write file", e)
            }
        })?;
        // placed after its data, so metadata never names missing data
        replace(&meta, |file| file.write_all(text.as_bytes()))
            .map_err(|e| local("write metadata", e))
    }
}

impl Driver for LocalFolder {
    fn limits(&self) -> Limits {
        self.limits
    }

    fn download_file(
        &self,
        name: &str,
        span: Option<Span>,
        out: &mut dyn Write,
    ) -> Result<u64, RemoteError> {
        crate::backup::bucket::progress::check_stop()?;
        let (data, _) = self.paths(name)?;
        if !data.is_file() {
            return Err(RemoteError::Missing);
        }
        let (mut file, span) = open_span(&data, span)?;
        file.seek(SeekFrom::Start(span.offset))
            .map_err(|e| local("seek", e))?;
        let mut buffer = [0u8; 256 * 1024];
        let mut left = span.length;
        let mut done = 0u64;
        let mut meter = crate::backup::bucket::progress::StopMeter::new();
        while left > 0 {
            let want = left.min(buffer.len() as u64) as usize;
            let n = file
                .read(&mut buffer[..want])
                .map_err(|e| local("copy", e))?;
            if n == 0 {
                return Err(RemoteError::Integrity(format!("{name} shrank while read")));
            }
            out.write_all(&buffer[..n]).map_err(|e| local("copy", e))?;
            meter.advance(n as u64)?;
            done += n as u64;
            left -= n as u64;
        }
        Ok(done)
    }

    fn stat(&self, name: &str) -> Result<Option<Stat>, RemoteError> {
        let (data, meta) = self.paths(name)?;
        let found = match fs::metadata(&data) {
            Ok(found) if found.is_file() => found,
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(local("stat", error)),
        };
        Ok(Some(Stat {
            bytes: found.len(),
            metadata: read_metadata(&meta)?,
            modified: modified(&found),
        }))
    }

    fn list(&self, prefix: &str) -> Result<Vec<Listed>, RemoteError> {
        let objects = self.root.join("objects");
        let mut found = Vec::new();
        let mut pending = vec![String::new()];
        while let Some(directory) = pending.pop() {
            let entries = match fs::read_dir(objects.join(&directory)) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(local("list", error)),
            };
            for entry in entries {
                let entry = entry.map_err(|e| local("list", e))?;
                let file = entry.file_name().to_string_lossy().into_owned();
                let name = if directory.is_empty() {
                    file
                } else {
                    format!("{directory}/{file}")
                };
                let kind = entry.file_type().map_err(|e| local("list", e))?;
                if kind.is_dir() {
                    pending.push(name);
                } else if kind.is_file()
                    && name.starts_with(prefix)
                    && !name.ends_with(".uploading")
                    && check_name(&name).is_ok()
                {
                    let (_, meta) = self.paths(&name)?;
                    let stat = entry.metadata().map_err(|e| local("list", e))?;
                    found.push(Listed {
                        bytes: stat.len(),
                        modified: modified(&stat),
                        metadata: Some(read_metadata(&meta)?),
                        name,
                    });
                }
            }
        }
        found.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(found)
    }

    fn delete(&self, name: &str) -> Result<(), RemoteError> {
        let (data, meta) = self.paths(name)?;
        for path in [data, meta] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(local("delete", error)),
            }
        }
        Ok(())
    }
}
