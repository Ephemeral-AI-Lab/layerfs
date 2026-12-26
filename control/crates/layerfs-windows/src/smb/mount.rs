//! Validate access roles and launch a new export.
use crate::local::{component, project, Home, Result};

pub struct Options {
    pub fold: bool,
    pub reader: String,
    pub writer: String,
}
pub(super) fn sid(account: &str) -> bool {
    account.strip_prefix("S-1-5-21-").is_some_and(|s| {
        s.split('-').count() == 4
            && s.split('-')
                .all(|part| part.parse::<u32>().is_ok() && part.bytes().all(|c| c.is_ascii_digit()))
    })
}
pub(super) fn drive_letter(path: &str) -> Result<()> {
    if path.len() != 2 || !path.as_bytes()[0].is_ascii_alphabetic() || !path.ends_with(':') {
        return Err("SMB requires a drive letter".into());
    }
    Ok(())
}
impl Options {
    pub fn check(&self) -> Result<()> {
        for account in [&self.reader, &self.writer] {
            if account != "-" && !sid(account) {
                return Err("expected an explicit Windows account SID".into());
            }
        }
        if self.reader != "-" && self.reader == self.writer {
            return Err("conflicting SMB roles".into());
        }
        Ok(())
    }
}

pub fn mount(
    home: &Home,
    id: &str,
    branch: &str,
    name: &str,
    path: &str,
    opts: Options,
) -> Result<String> {
    opts.check()?;
    drive_letter(path)?;
    let (store, _) = project(id)?;
    component(branch)?;
    if home.endpoint(name)?.try_exists()? {
        return Err("workspace name already in use".into());
    }
    if !super::has_route(home, store)? {
        return Err("SMB requires a separate WSL Store created with --backend smb".into());
    }
    crate::channel::launch_host(
        name,
        &[
            "__smb-host",
            id,
            branch,
            name,
            path,
            if opts.fold { "fold" } else { "exact" },
            &opts.reader,
            &opts.writer,
        ],
    )
}
