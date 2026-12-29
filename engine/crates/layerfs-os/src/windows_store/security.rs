//! A deliberately narrow, fail-closed subset of Windows private ACLs.
//! Each input is copied out of the OS before parsing. No SID pointers.
use super::{invalid, native};
use std::{fs::File, io};

fn word(data: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_le_bytes(
        data.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn dword(data: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?) as usize)
}

fn sid(bytes: &[u8]) -> Option<&[u8]> {
    match bytes {
        [1, n @ 1..=15, ..] => bytes.get(..8 + usize::from(*n) * 4),
        _ => None,
    }
}

/// Require ownership and full access by this process's user. Only
/// LocalSystem may also have an allow entry. No group, callback, object
/// or conditional ACEs. A Store directory has to pass this policy on
/// to its immediate files and subdirectories.
fn private(descriptor: &[u8], token: &[u8], directory: bool) -> Option<()> {
    const SYSTEM: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
    const SELF_RELATIVE_DACL: usize = 0x8004;
    const FILE_ALL_ACCESS: usize = 0x001f_01ff;
    let user = sid(token)?;
    let descriptor_flags = word(descriptor, 2)?;
    let owner = dword(descriptor, 4)?;
    let acl = dword(descriptor, 16)?;
    if descriptor[0] != 1
        || descriptor_flags & SELF_RELATIVE_DACL != SELF_RELATIVE_DACL
        || owner < 20
        || acl < 20
        || owner % 4 != 0
        || acl % 4 != 0
        || sid(descriptor.get(owner..)?)? != user
    {
        return None;
    }
    let list = descriptor.get(acl..)?;
    let list = list.get(..word(list, 2)?)?;
    if !matches!(list.first(), Some(2 | 4)) {
        return None;
    }
    let count = word(list, 4)?;
    let mut entries = list.get(8..)?;
    let mut allowed = false;
    for _ in 0..count {
        let size = word(entries, 2)?;
        let ace = entries.get(..size)?;
        let trustee = sid(ace.get(8..)?)?;
        if ace[0] != 0
            || ace[1] & !0x13 != 0
            || trustee.len() + 8 != size
            || (trustee != SYSTEM && trustee != user)
        {
            return None;
        }
        if trustee == user && dword(ace, 4)? == FILE_ALL_ACCESS && (!directory || ace[1] & 3 == 3) {
            allowed = true;
        }
        entries = entries.get(size..)?;
    }
    allowed.then_some(())
}

pub(super) fn check(file: &File, directory: bool, user: &[u8]) -> io::Result<()> {
    private(&native::security(file)?, user, directory).ok_or_else(invalid)
}
