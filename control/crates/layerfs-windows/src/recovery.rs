//! Only an explicit recovery can replace an abandoned host registration.
//! Death releases the kernel-enforced sharing restriction. A lost reply,
//! a reused PID or a slow listener is never treated as proof of death.
use super::local::{component, hex, project, random, read, Home, Result};
use layerfs_win32::{ntfs, private};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::Path,
};

pub(crate) fn lease(dir: &Path, create: bool) -> Result<File> {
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
    home: &Home,
    name: &str,
    id: &str,
    branch: &str,
    nonce: &str,
    options: super::MountOptions,
) -> Result<Claim> {
    let endpoint = home.endpoint(name)?;
    let raw = read(&endpoint)?;
    let record = std::str::from_utf8(&raw)?;
    let fields: Vec<_> = record.split('\n').collect();
    if nonce.len() != 64
        || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
        || fields.len() != 7
        || fields[2..6] != [options.tag(), nonce, id, branch]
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

pub(crate) fn register(
    endpoint: &Path,
    dir: &Path,
    previous: Option<Claim>,
    record: &[u8],
) -> Result<()> {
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

pub fn recover(home: &Home, workspace: &str, point: Option<&str>, pending: bool) -> Result<String> {
    let name = workspace
        .strip_prefix("host:")
        .ok_or("expected host:NAME")?;
    let endpoint = home.endpoint(name)?;
    let raw = read(&endpoint)?;
    let record = std::str::from_utf8(&raw)?;
    let parts: Vec<_> = record.split('\n').collect();
    let [_, key, version, nonce, id, branch, original] = parts.as_slice() else {
        return Err("unknown recovery record, preserve it for inspection".into());
    };
    if matches!(*version, "smb2" | "smb2i") {
        if !pending {
            return Err("use --pending to reconnect to the live WSL Workspace".into());
        }
        component(branch)?;
        project(id)?;
        super::smb::validate_token(nonce)?;
        return super::channel::launch_host(
            name,
            &[
                "__smb-resume",
                id,
                branch,
                name,
                point.unwrap_or(original),
                version,
                nonce,
            ],
        );
    }
    if *version == "smb1" {
        return Err("SMB uses a Linux Workspace. Preserve the registration and inspect the WSL home. WinFsp recovery is unavailable.".into());
    }
    if key.len() != 128 || nonce.len() != 64 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid owner identity".into());
    }
    let options = if *version == "v2" {
        super::MountOptions::default()
    } else {
        super::MountOptions::from_tag(version)
            .ok_or("unknown recovery record, preserve it for inspection")?
    };
    options.validate(point.unwrap_or(original))?;
    project(id)?;
    component(branch)?;
    if pending {
        if *version == "v2" {
            return Err("this registration has no recovery boundary".into());
        }
        let mounted = super::channel::launch(
            home,
            id,
            branch,
            name,
            point.unwrap_or(original),
            Some(nonce),
            options,
        )?;
        return Ok(format!(
            "{mounted} restored uncommitted overlay; preserved overlay-{nonce}"
        ));
    }
    let dir = home.directory().join(format!("overlay-{nonce}"));
    private::check(&dir)?;
    let _owner = lease(&dir, false)?;
    // No owner of this overlay can replace the record while we hold the lease.
    if read(&endpoint)? != raw {
        return Err("registration changed".into());
    }
    let path = point.unwrap_or(original);
    super::session::validate_point(path)?;
    super::Drive::version()?;
    let archive = dir.join(format!("abandoned-{}.endpoint", hex(&random::<16>()?)));
    fs::rename(&endpoint, archive)?;
    // A workspace overlay is disposable MEMORY/OFF storage. Never reattach
    // a possibly torn file, replay an operation or invent a successful Commit.
    let mounted = super::mount(home, id, branch, name, path, options).map_err(|e| {
        format!(
            "old registration archived at {}, inspect {id} {branch}: {e}",
            dir.display()
        )
    })?;
    Ok(format!("{mounted} recovered from committed Branch head; uncommitted data not restored; preserved {}",dir.display()))
}
