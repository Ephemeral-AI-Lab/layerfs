//! Only an explicit recovery can replace an abandoned host registration.
//! Death releases the kernel-enforced sharing restriction. A lost reply,
//! a reused PID or a slow listener is never treated as proof of death.
use super::local::{hex, random, read, Directory, Result};
use layerfs_win32::{ntfs, private};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::Path,
};

pub fn lease(dir: &Path, create: bool) -> Result<File> {
    let path = dir.join("owner.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(create)
        .share_mode(1) // FILE_SHARE_READ, no other writer and no delete
        .custom_flags(0x00200000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(&path)
        .map_err(|e| format!("owner lease unavailable (possibly still active): {e}"))?;
    ntfs::checked_file(&file, &path)?;
    Ok(file)
}

pub struct Claim {
    pub dir: std::path::PathBuf,
    record: Vec<u8>,
    _lease: File,
}
pub(crate) fn claim(
    home: &Directory,
    name: &str,
    id: &str,
    branch: &str,
    nonce: &str,
    tag: &str,
) -> Result<Claim> {
    let endpoint = home.endpoint(name)?;
    let raw = read(&endpoint)?;
    let record = std::str::from_utf8(&raw)?;
    let fields: Vec<_> = record.split('\n').collect();
    if nonce.len() != 64
        || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
        || fields.len() != 7
        || fields[2..6] != [tag, nonce, id, branch]
    {
        return Err("recovery identity changed".into());
    }
    let dir = home.directory().join(format!("overlay-{nonce}"));
    private::check(&dir)?;
    let _lease = lease(&dir, false)?;
    if read(&endpoint)? != raw {
        return Err("registration changed".into());
    }
    Ok(Claim {
        dir,
        record: raw,
        _lease,
    })
}

// A failed write may have created a short file. Only remove a name this
// invocation created, and retain the original error if cleanup also fails.
fn write_record(path: &Path, bytes: &[u8], publish: impl FnOnce() -> Result<()>) -> Result<()> {
    let mut file = File::create_new(path)?;
    let written = file.write_all(bytes);
    drop(file);
    if let Err(error) = written.map_err(Into::into).and_then(|()| publish()) {
        if let Err(cleanup) = fs::remove_file(path) {
            return Err(format!(
                "{error}, remove incomplete registration {}: {cleanup}",
                path.display()
            )
            .into());
        }
        return Err(error);
    }
    Ok(())
}

pub fn register(endpoint: &Path, dir: &Path, previous: Option<Claim>, record: &[u8]) -> Result<()> {
    let Some(prior) = previous else {
        // Competing first mounts must never replace each other's registration.
        return write_record(endpoint, record, || Ok(()));
    };
    // Keep both owner leases until a single same-volume rename replaces
    // the old name. Neither staging nor archival can invalidate it.
    let staged = dir.join("next.endpoint");
    let archive = prior
        .dir
        .join(format!("abandoned-{}.endpoint", hex(&random::<16>()?)));
    write_record(&staged, record, || {
        write_record(&archive, &prior.record, || {
            fs::rename(&staged, endpoint)?;
            Ok(())
        })
    })
}
