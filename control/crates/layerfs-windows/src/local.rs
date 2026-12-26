//! Private per-user home for the opt-in Windows route.
use layerfs_win32::private;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| format!("Windows randomness unavailable: {e}"))?;
    Ok(bytes)
}
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
pub(crate) fn component(s: &str) -> Result<&str> {
    if s.is_empty()
        || !s.as_bytes()[0].is_ascii_alphanumeric()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || s.ends_with('.')
    {
        return Err("expected a simple name made of letters, digits, dots, - or _".into());
    }
    Ok(s)
}
pub(crate) fn project(s: &str) -> Result<(&str, &str)> {
    let (store, name) = s.split_once('/').ok_or("expected store/project")?;
    Ok((component(store)?, component(name)?))
}
pub(crate) fn read(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    layerfs_win32::ntfs::checked_file(&file, path)?;
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err("oversized control record".into());
    }
    Ok(bytes)
}
pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    file.write_all(bytes)?;
    Ok(())
}
pub struct Home(pub(crate) PathBuf);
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
        private::check(&path)?;
        Ok(Self(path))
    }
    pub fn directory(&self) -> &Path {
        &self.0
    }
    pub fn stores(&self) -> Result<Vec<String>> {
        let mut result = Vec::new();
        for item in fs::read_dir(&self.0)? {
            let entry = item?;
            if let Some(s) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_prefix("store-"))
            {
                if entry.path().join("authority").try_exists()?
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
        Ok(self.0.join(format!("store-{}", component(name)?)))
    }
    pub(crate) fn endpoint(&self, name: &str) -> Result<PathBuf> {
        Ok(self.0.join(format!("mount-{}.endpoint", component(name)?)))
    }
}
