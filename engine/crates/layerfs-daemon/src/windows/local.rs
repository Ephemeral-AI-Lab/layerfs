//! Private endpoint and overlay paths shared by Windows mount owners.
use std::{
    fs,
    path::{Path, PathBuf},
};
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| format!("Windows randomness unavailable: {e}"))?;
    Ok(bytes)
}
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("format to String");
    }
    text
}
pub fn component(s: &str) -> Result<&str> {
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
pub fn project(s: &str) -> Result<(&str, &str)> {
    let (store, name) = s.split_once('/').ok_or("expected store/project")?;
    Ok((component(store)?, component(name)?))
}
pub fn read(path: &Path) -> Result<Vec<u8>> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = fs::File::options()
        .read(true)
        .custom_flags(0x00200000) // FILE_FLAG_OPEN_REPARSE_POINT
        .open(path)?;
    layerfs_win32::ntfs::checked_file(&file, path)?;
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err("oversized control record".into());
    }
    Ok(bytes)
}

pub struct Directory(PathBuf);
impl Directory {
    pub fn checked(path: PathBuf) -> Result<Self> {
        if !path.is_absolute() {
            return Err("expected an absolute Windows daemon directory".into());
        }
        layerfs_win32::ntfs::local(&path)?;
        layerfs_win32::private::check(&path)?;
        Ok(Self(path))
    }
    pub fn directory(&self) -> &Path {
        &self.0
    }
    pub fn endpoint(&self, name: &str) -> Result<PathBuf> {
        Ok(self.0.join(format!("mount-{}.endpoint", component(name)?)))
    }
}
