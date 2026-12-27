//! Guest-side enumeration using only the caller's mapped drive and Windows
//! handles. A visible set is not the server's inode link count.
use super::store::{once, process};
use crate::local::Result;
use layerfs_win32::ntfs::source_info;
use std::{
    fmt::Write,
    fs::{self, File},
    io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

fn open(path: &Path) -> io::Result<File> {
    // FILE_FLAG_OPEN_REPARSE_POINT. The share disables symlink traversal too.
    let file = File::options()
        .read(true)
        .custom_flags(0x00200000)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

pub fn visible_links(drive: &str, path: &str) -> Result<String> {
    super::drive_letter(drive)?;
    let name = layerfs_win32::links::relative(path, false)?;
    // Only an ASCII drive letter and a colon can enter this fixed query.
    let mut cmd = process("pwsh")?;
    once(cmd.args(["-NoProfile","-NonInteractive","-Command",&format!(
        r#"$ErrorActionPreference='Stop'
        $m=Get-SmbMapping -LocalPath '{drive}'
        if ($m.Status -ne 'OK' -or $m.RemotePath -notmatch '^\\\\127\.0\.0\.1\\lfs-[a-f0-9]{{32}}-(owner|reader|writer)$') {{ throw 'expected a LayerFS SMB drive' }}"#
    )]))?;
    let root = PathBuf::from(format!(r"{drive}\"));
    let target = open(&root.join(name))?;
    let (volume, index, changed) = source_info(&target)?;
    if index == 0 {
        return Err("no stable Windows file ID".into());
    }
    let mut stack = vec![root.read_dir()?];
    let (mut found, mut skipped) = (0u64, 0u64);
    let mut names = String::new();
    while let Some(dir) = stack.last_mut() {
        let Some(entry) = dir.next() else {
            stack.pop();
            continue;
        };
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.file_attributes() & 0x400 != 0 {
            skipped += 1;
            continue;
        }
        if meta.is_dir() {
            match fs::read_dir(&path) {
                Ok(child) => stack.push(child),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => skipped += 1,
                Err(e) => return Err(e.into()),
            }
        } else if meta.is_file() {
            let file = match open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    skipped += 1;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let (v, id, _) = source_info(&file)?;
            if (v, id) == (volume, index) {
                let relative = path
                    .strip_prefix(&root)?
                    .to_str()
                    .ok_or("non-Unicode SMB name")?;
                write!(names, "\n{}", relative.replace('\\', "/"))?;
                found += 1;
            }
        }
    }
    if found == 0 || source_info(&target)? != (volume, index, changed) {
        return Err("file changed during visible link enumeration".into());
    }
    Ok(format!("visible={found} skipped={skipped}{names}"))
}
