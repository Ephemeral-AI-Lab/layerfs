//! A move records the same random operation id in the home intent and
//! leftover.by. On each machine only the step lock contains the corresponding
//! physical fingerprint. Never authorize a leftover by preparing it anew.
use super::step_request::StepFrame;
use super::step_run::with_suffix;
use layerfs_home::lock::entity::EntityLock;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_persistence::Lifetime;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

type Result<T> = std::result::Result<T, SdkRefusal>;

fn changed() -> SdkRefusal {
    refused("Conflict", "the original Store copy is missing or changed")
}

/// Never open a SQLite descriptor just to compare a file. Its close can
/// release process-wide SQLite locks. Home record writes change directory
/// times, so only use device and inode for the containing directory.
pub(super) fn fingerprint(file: &Path, owner: &str, state: &str) -> Result<[u8; 32]> {
    fingerprint_with(file, owner, state, None, None)
}

pub(super) fn incoming(file: &Path, owner: &str, meta: std::fs::Metadata) -> Result<[u8; 32]> {
    fingerprint_with(file, owner, "incoming", Some(meta), None)
}

fn fingerprint_with(
    file: &Path,
    owner: &str,
    state: &str,
    mut incoming: Option<std::fs::Metadata>,
    removed: Option<&str>,
) -> Result<[u8; 32]> {
    let dir = std::fs::symlink_metadata(file.parent().unwrap()).map_err(failed)?;
    if !dir.is_dir() {
        return Err(changed());
    }
    let mut hash =
        Sha256::new().chain_update(format!("{state}:{owner}:{}:{}", dir.dev(), dir.ino()));
    let parts: &[&str] = match state {
        "snapshot" => &[""],
        "incoming" | "verified" => &[".incoming"],
        _ => &["", "-wal", "-shm", "-journal", ".incoming"],
    };
    for suffix in parts {
        if removed == Some(*suffix) {
            hash.update("/absent");
            continue;
        }
        // Only a descriptor supplied by the writer may be unnamed. Every
        // pathname used for cleanup still has to be a single-link file.
        let descriptor = incoming.is_some();
        let meta = incoming
            .take()
            .map_or_else(|| std::fs::symlink_metadata(with_suffix(file, suffix)), Ok);
        match meta {
            Ok(m) if m.is_file() && (m.nlink() == 1 || (descriptor && m.nlink() == 0)) => {
                // A partial grows with each chunk. A stable birth time keeps
                // its proof valid across appends. Without that evidence we
                // update the proof after writing instead. Verified and closed
                // files always include size and change time.
                if state == "incoming" {
                    if let Ok(birth) = m.created().and_then(|t| {
                        t.duration_since(std::time::UNIX_EPOCH)
                            .map_err(std::io::Error::other)
                    }) {
                        hash.update(format!(
                            "/{}:{}:born:{}",
                            m.dev(),
                            m.ino(),
                            birth.as_nanos()
                        ));
                        continue;
                    }
                }
                hash.update(format!(
                    "/{}:{}:{}:{}:{}",
                    m.dev(),
                    m.ino(),
                    m.len(),
                    m.ctime(),
                    m.ctime_nsec()
                ));
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && !suffix.is_empty()
                    && parts.len() > 1 =>
            {
                hash.update("/absent")
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(failed(e)),
            _ => return Err(changed()),
        }
    }
    Ok(hash.finalize().into())
}

pub(super) fn require(lock: &EntityLock, proof: &[u8; 32]) -> Result<()> {
    if lock.remembered()?.as_ref() != Some(proof) {
        return Err(changed());
    }
    Ok(())
}

pub(super) fn binding(
    file: &Path,
    frame: &StepFrame,
    store_x: Option<&Arc<Lifetime>>,
) -> Result<()> {
    let Some(SdkValue::Bytes(binding)) = frame.store_record.as_ref().and_then(|r| r.get("binding"))
    else {
        return Err(changed());
    };
    verify_binding_with(file, binding, store_x)
}

pub(super) fn verify_binding(file: &Path, binding: &[u8]) -> Result<()> {
    verify_binding_with(file, binding, None)
}

fn verify_binding_with(file: &Path, binding: &[u8], store_x: Option<&Arc<Lifetime>>) -> Result<()> {
    let matched = match store_x {
        Some(x) => layerfs_persistence::diagnostic::sqlite_copy_identity_under(file, binding, x),
        None => layerfs_persistence::diagnostic::sqlite_copy_identity(file, binding),
    };
    if !matched.map_err(super::diagnostic::open_refusal)? {
        return Err(changed());
    }
    Ok(())
}

pub(super) fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(failed(e)),
    }
}

pub(super) fn bare(file: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        if exists(&with_suffix(file, suffix))? {
            return Err(changed());
        }
    }
    Ok(())
}

/// Rename changes ctime. Bind the original verified bytes, physical file
/// and directory instead. A fresh inode with identical bytes cannot match.
pub(super) fn installation(path: &Path, owner: &str, sha: &str) -> Result<[u8; 32]> {
    let dir = std::fs::symlink_metadata(path.parent().unwrap()).map_err(failed)?;
    let m = std::fs::symlink_metadata(path).map_err(failed)?;
    if !dir.is_dir() || !m.is_file() || m.nlink() != 1 {
        return Err(changed());
    }
    let birth = m
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|age| age.as_nanos());
    Ok(Sha256::digest(format!(
        "install:{owner}:{}:{}:{}:{}:{birth:?}:{}:{}:{}:{sha}",
        dir.dev(),
        dir.ino(),
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    ))
    .into())
}

/// Record exactly what will remain after each unlink. No replacement
/// sidecar or database can be adopted after a crash between unlinks.
pub(super) fn remove_sidecars(file: &Path, lock: &EntityLock, owner: &str) -> Result<()> {
    for suffix in ["-wal", "-journal", "-shm", ".incoming"] {
        let path = with_suffix(file, suffix);
        if exists(&path)? {
            let next = fingerprint_with(file, owner, "copy", None, Some(suffix))?;
            require(lock, &fingerprint(file, owner, "copy")?)?;
            lock.prepare_change(&next)?;
            std::fs::remove_file(path).map_err(failed)?;
            crate::admin::stage::stage!("store.move", "SidecarRemoved", false);
            lock.finish_change(&next)?;
        }
    }
    Ok(())
}

/// Staging alone is never evidence for deleting a Store. Only a pending
/// installation can use the rename-stable proof under exclusive admission.
pub(super) fn check_delete(file: &Path, lock: &EntityLock, owner: &str) -> Result<()> {
    let incoming = with_suffix(file, ".incoming");
    if exists(file)? {
        let current = fingerprint(file, owner, "copy")?;
        if lock.remembered()? != Some(current) {
            let pending = lock.pending_change()?.ok_or_else(changed)?;
            if pending != current {
                bare(file)?;
                if exists(&incoming)? {
                    return Err(changed());
                }
                let (_, sha) =
                    crate::backup::bucket::pieces::sha256_file_stoppable(file, None, None)
                        .map_err(|_| changed())?;
                if installation(file, owner, &layerfs_protocol::sdk::hex(&sha))? != pending
                    || fingerprint(file, owner, "copy")? != current
                {
                    return Err(changed());
                }
            }
            lock.finish_change(&current)?;
        }
    } else {
        bare(file)?;
        if exists(&incoming)? {
            check_partial(file, lock, owner)?;
        }
    }
    Ok(())
}

pub(super) fn absent(file: &Path) -> Result<()> {
    bare(file)?;
    if exists(file)? || exists(&with_suffix(file, ".incoming"))? {
        return Err(changed());
    }
    Ok(())
}

pub(super) fn check_partial(file: &Path, lock: &EntityLock, owner: &str) -> Result<()> {
    let remembered = lock.remembered()?.ok_or_else(changed)?;
    if fingerprint(file, owner, "incoming")? != remembered {
        let verified = fingerprint(file, owner, "verified")?;
        if verified != remembered && lock.pending_change()? != Some(verified) {
            return Err(changed());
        }
    }
    Ok(())
}
