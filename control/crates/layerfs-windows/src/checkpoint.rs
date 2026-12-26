//! An explicit, retained artifact separate from the disposable Workspace.
//! A checkpoint never moves a Branch or claims a crashed name.
use super::{
    channel,
    local::{component, hex, project, random},
    Home, MountOptions, Result,
};
use layerfs_daemon::Owner;
use layerfs_overlay::{WindowsExport, WindowsImport};
use layerfs_store_service::{store::BoundWorkspace, ServiceClass::General};
use layerfs_win32::{ntfs, private};
use std::{
    fs::{File, OpenOptions},
    os::windows::fs::OpenOptionsExt,
};

fn open(home: &Home, token: &str, create: bool) -> Result<File> {
    if token.len() != 32
        || !token
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("expected a lowercase checkpoint id".into());
    }
    private::check(home.directory())?;
    let path = home.directory().join(format!("checkpoint-{token}.lfc"));
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create_new(create)
        .share_mode(1) // FILE_SHARE_READ only throughout validation and use
        .custom_flags(0x00200000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(&path)?;
    ntfs::checked_file(&file, &path)?;
    Ok(file)
}

fn free(home: &Home, name: &str) -> Result<()> {
    if name.to_ascii_lowercase().starts_with("auto-") || home.endpoint(name)?.try_exists()? {
        return Err("checkpoint recovery requires a fresh explicit Workspace name".into());
    }
    Ok(())
}

pub fn restore(home: &Home, workspace: &str, token: &str, path: &str) -> Result<String> {
    let name = workspace
        .strip_prefix("host:")
        .ok_or("expected host:<name>")?;
    free(home, name)?;
    // No paths from the file. The host authenticates the complete artifact
    // against the selected Store before opening the database or binding.
    let bytes = WindowsImport::context(open(home, token, false)?)?;
    let mut hints = std::str::from_utf8(&bytes)?.split('\n');
    let tag = hints.next().ok_or("missing mode")?;
    let id = hints.next().ok_or("missing project")?;
    let branch = hints.next().ok_or("missing branch")?;
    if hints.next() != Some(token) || hints.next().is_some() {
        return Err("checkpoint id mismatch".into());
    }
    project(id)?;
    component(branch)?;
    MountOptions::from_tag(tag)
        .ok_or("invalid checkpoint mode")?
        .validate(path)?;
    channel::launch_host(
        name,
        &[
            "__winfsp-host",
            tag,
            id,
            branch,
            name,
            path,
            &format!("checkpoint-{token}"),
        ],
    )
}

pub(crate) struct Source<'a> {
    pub home: &'a Home,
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
            open(self.home, token, false)?,
            self.context(token).as_bytes(),
            &self.authority,
        )?)
    }

    /// The dispatcher is paused, the owner lock is released between batches.
    pub fn export(&self, owner: &Owner, workspace: &BoundWorkspace) -> Result<String> {
        let token = hex(&random::<16>()?);
        let context = self.context(&token);
        let key = self.authority;
        let route = workspace.route();
        let mut data = owner.client().call(route, General, None, move |db| {
            WindowsExport::begin(db, context.as_bytes(), &key)
        })?;
        let mut file = open(self.home, &token, true)?;
        loop {
            data = owner
                .client()
                .call(route, General, None, move |db| data.read_batch(db))?;
            if data.write_batch(&mut file)? {
                break;
            }
        }
        // Only the explicit user export is persistent. Never flush the backing.
        file.sync_all()?;
        Ok(format!("checkpoint {token}"))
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
