//! Private per-user home for the opt-in Windows route.
use layerfs_win32::private;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

use layerfs_daemon::windows::local::Directory;
pub use layerfs_daemon::windows::local::{component, hex, project, random, read, Result};
pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

pub struct Home(Directory);
impl std::ops::Deref for Home {
    type Target = Directory;
    fn deref(&self) -> &Directory {
        &self.0
    }
}
impl Home {
    pub fn open() -> Result<Self> {
        let parent = match env::var_os("LAYERFS_ROOT") {
            Some(root) => PathBuf::from(root),
            None => PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("missing LOCALAPPDATA")?),
        };
        if !parent.is_absolute() {
            return Err("expected an absolute Windows home".into());
        }
        layerfs_win32::ntfs::local(&parent)?;
        let path = parent.join("LayerFS-native");
        if !path.try_exists()? {
            private::create(&path)?;
        }
        Ok(Self(Directory::checked(path)?))
    }
    pub fn stores(&self) -> Result<Vec<String>> {
        let mut result = Vec::new();
        for item in fs::read_dir(self.directory())? {
            let entry = item?;
            if let Some(s) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_prefix("store-"))
            {
                if entry.path().join("authority").try_exists()?
                    || entry.path().join("pg-authority").try_exists()?
                    || entry.path().join("smb-route").try_exists()?
                {
                    result.push(s.to_owned())
                }
            }
        }
        result.sort();
        Ok(result)
    }
    pub(crate) fn store(&self, name: &str) -> Result<PathBuf> {
        Ok(self.directory().join(format!("store-{}", component(name)?)))
    }
}
