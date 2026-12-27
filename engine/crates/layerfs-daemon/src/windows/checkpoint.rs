//! An explicit, retained artifact separate from the disposable Workspace.
//! A checkpoint never moves a Branch or claims a crashed name.
use super::{
    local::{component, hex, project, random},
    Directory, MountOptions, Result,
};
use crate::Owner;
use layerfs_overlay::{WindowsExport, WindowsImport};
use layerfs_store_service::{store::BoundWorkspace, ServiceClass::General};
use layerfs_win32::{ntfs, private};
use std::{
    fs::{File, OpenOptions},
    os::windows::fs::OpenOptionsExt,
};

fn hex_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// A manual receipt names one immutable file. Each automatic version has
/// its own authenticated ID, but all versions of a slot use the same path.
fn slot(id: &str) -> Result<&str> {
    if hex_id(id) {
        return Ok(id);
    }
    if let Some(body) = id.strip_prefix("auto-") {
        let (key, version) = body
            .split_once('-')
            .map_or((body, None), |(a, b)| (a, Some(b)));
        if hex_id(key) && version.is_none_or(hex_id) {
            return Ok(&id[..37]);
        }
    }
    Err("expected a lowercase checkpoint id".into())
}

fn location(home: &Directory, token: &str) -> Result<std::path::PathBuf> {
    private::check(home.directory())?;
    Ok(home
        .directory()
        .join(format!("checkpoint-{}.lfc", slot(token)?)))
}

fn open(home: &Directory, token: &str) -> Result<File> {
    checked(&location(home, token)?, false)
}

fn checked(path: &std::path::Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create_new(create)
        .share_mode(1) // FILE_SHARE_READ only throughout validation and use
        .custom_flags(0x00200000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(path)?;
    ntfs::checked_file(&file, path)?;
    Ok(file)
}

fn selected<'a>(requested: &str, stored: &'a str) -> Result<&'a str> {
    let saved = slot(stored)?;
    if (stored.starts_with("auto-") && stored == saved)
        || (requested != stored && requested != saved)
    {
        return Err("checkpoint id mismatch".into());
    }
    Ok(stored)
}

fn free(home: &Directory, name: &str) -> Result<()> {
    if name.to_ascii_lowercase().starts_with("auto-") || home.endpoint(name)?.try_exists()? {
        return Err("checkpoint recovery requires a fresh explicit Workspace name".into());
    }
    Ok(())
}

/// Hints for locating a Store. The daemon authenticates the artifact before use.
pub struct Plan {
    pub id: String,
    pub branch: String,
    pub token: String,
    pub options: MountOptions,
}
pub fn checkpoint_plan(home: &Directory, name: &str, token: &str, path: &str) -> Result<Plan> {
    free(home, name)?;
    // No paths from the file. The host authenticates the complete artifact
    // against the selected Store before opening the database or binding.
    let bytes = WindowsImport::context(open(home, token)?)?;
    let mut hints = std::str::from_utf8(&bytes)?.split('\n');
    let tag = hints.next().ok_or("missing mode")?;
    let id = hints.next().ok_or("missing project")?;
    let branch = hints.next().ok_or("missing branch")?;
    // Pin the version read here across the child handoff, even when the
    // caller asked for the latest automatic checkpoint by its slot.
    let token = selected(token, hints.next().ok_or("missing checkpoint id")?)?;
    if hints.next().is_some() {
        return Err("checkpoint id mismatch".into());
    }
    project(id)?;
    component(branch)?;
    let options = MountOptions::from_tag(tag).ok_or("invalid checkpoint mode")?;
    options.validate(path)?;
    Ok(Plan {
        id: id.into(),
        branch: branch.into(),
        token: token.into(),
        options,
    })
}
pub(crate) struct Source<'a> {
    pub home: &'a Directory,
    pub id: &'a str,
    pub branch: &'a str,
    pub options: MountOptions,
    pub authority: [u8; 32],
}

impl Source<'_> {
    fn context(&self, token: &str) -> String {
        format!(
            "{}\n{}\n{}\n{token}",
            self.options.tag(),
            self.id,
            self.branch
        )
    }
    pub fn verify(&self, name: &str, token: &str) -> Result<WindowsImport> {
        free(self.home, name)?;
        component(self.branch)?;
        Ok(WindowsImport::open(
            open(self.home, token)?,
            self.context(token).as_bytes(),
            &self.authority,
        )?)
    }

    /// The dispatcher is paused, the owner lock is released between batches.
    pub fn export(&self, owner: &Owner, workspace: &BoundWorkspace) -> Result<String> {
        let token = hex(&random::<16>()?);
        self.write(owner, workspace, &token, &location(self.home, &token)?)?;
        Ok(format!("checkpoint {token}"))
    }

    /// Flush a fresh file, then replace only this mount's own previous
    /// version. Never truncate a valid checkpoint or publish a fragment.
    pub(crate) fn rotate(
        &self,
        owner: &Owner,
        workspace: &BoundWorkspace,
        name: &str,
        prior: Option<(u64, u64)>,
    ) -> Result<(String, (u64, u64))> {
        let dst = location(self.home, name)?;
        let token = format!("{name}-{}", hex(&random::<16>()?));
        let tmp = self
            .home
            .directory()
            .join(format!("checkpoint-{token}.tmp"));
        let identity = self.write(owner, workspace, &token, &tmp)?;
        if let Some(expected) = prior {
            let file = checked(&dst, false)?;
            if ntfs::checked_file(&file, &dst)?.identity != expected {
                return Err("automatic checkpoint replaced".into());
            }
        } else if dst.try_exists()? {
            return Err("automatic checkpoint slot occupied".into());
        }
        // A concurrent importer holds the old file without delete sharing.
        // In that case rename fails, the old receipt is still usable and
        // this timer stops. Partial files are never candidates for import.
        ntfs::install_checkpoint(&tmp, &dst, prior.is_some())?;
        // A pre-rename flush only covers the temporary file. Acknowledge
        // this version only after observing and flushing the installed
        // name. Failure here is an uncertain installation, never a retry.
        let confirm = || -> Result<()> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(1)
                .custom_flags(0x00200000) // FILE_FLAG_OPEN_REPARSE_POINT
                .open(&dst)?;
            if ntfs::checked_file(&file, &dst)?.identity != identity {
                return Err("automatic checkpoint installation changed".into());
            }
            file.sync_all()?;
            Ok(())
        };
        if let Err(error) = confirm() {
            return Err(format!("automatic checkpoint installation unconfirmed: {error}").into());
        }
        Ok((token, identity))
    }

    fn write(
        &self,
        owner: &Owner,
        workspace: &BoundWorkspace,
        token: &str,
        path: &std::path::Path,
    ) -> Result<(u64, u64)> {
        let context = self.context(token);
        let key = self.authority;
        let route = workspace.route();
        let mut data = owner.client().call(route, General, None, move |db| {
            WindowsExport::begin(db, context.as_bytes(), &key)
        })?;
        let mut file = checked(path, true)?;
        loop {
            data = owner
                .client()
                .call(route, General, None, move |db| data.read_batch(db))?;
            if data.write_batch(&mut file)? {
                break;
            }
        }
        // Only opt-in exports are persistent. Never flush the backing.
        file.sync_all()?;
        Ok(ntfs::checked_file(&file, path)?.identity)
    }
}

pub(crate) fn import(
    owner: &Owner,
    workspace: &BoundWorkspace,
    mut data: WindowsImport,
    lease: File,
) -> Result<()> {
    let route = workspace.route();
    while data.read_batch()? {
        data = owner
            .client()
            .call(route, General, None, move |db| data.install_batch(db))
            .map_err(|e| format!("install checkpoint: {e:?}"))?;
    }
    owner
        .client()
        .call(route, General, None, move |db| data.finish(db, lease))
        .map_err(|e| format!("activate checkpoint: {e:?}"))?;
    Ok(())
}
