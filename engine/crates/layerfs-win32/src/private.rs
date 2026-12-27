//! Private Store and control directories. Restrict access to the process user.
use std::{io, os::windows::ffi::OsStrExt, path::Path, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::CreateDirectoryW,
    System::Threading::*,
};

struct Allocation(*mut std::ffi::c_void);
impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: Win32 owns these LocalAlloc buffers until released here.
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut text: Vec<_> = path.as_os_str().encode_wide().collect();
    if text.contains(&0) {
        return Err(io::Error::other("NUL in path"));
    }
    text.push(0);
    Ok(text)
}

fn user<T>(use_sid: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
    let mut token = null_mut();
    let mut buf = [0usize; 64];
    let mut size = 0;
    // SAFETY: aligned storage for TOKEN_USER and its inline SID. The borrowed
    // pointer cannot outlive this call. Token handles are closed on both paths.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut size,
        );
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(error);
        }
        use_sid((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

/// Create a private directory atomically. Existing directories are never adopted here.
pub fn create(path: &Path) -> io::Result<()> {
    let path = wide(path)?;
    user(|sid| {
        // SAFETY: the SID is from the live token buffer. The descriptor lives
        // through CreateDirectoryW and its owner and sole inheritable ACE match.
        unsafe {
            let mut raw = null_mut();
            if ConvertSidToStringSidW(sid, &mut raw) == 0 {
                return Err(io::Error::last_os_error());
            }
            let _raw = Allocation(raw.cast());
            let mut len = 0;
            while *raw.add(len) != 0 {
                len += 1
            }
            let id = String::from_utf16(std::slice::from_raw_parts(raw, len))
                .map_err(io::Error::other)?;
            let sddl: Vec<_> = format!("O:{id}D:P(A;OICI;FA;;;{id})")
                .encode_utf16()
                .chain([0])
                .collect();
            let mut sd = null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let _sd = Allocation(sd);
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            if CreateDirectoryW(path.as_ptr(), &sa) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    })
}

/// Require the same owner-only protected DACL on each subsequent open.
pub fn check(path: &Path) -> io::Result<()> {
    crate::ntfs::local(path)?;
    let text = wide(path)?;
    user(|sid| {
        let denied = || {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected the current user's protected directory",
            )
        };
        // SAFETY: all returned pointers refer to the system descriptor kept
        // alive by _sd. GetAce is used only for a single validated access ACE.
        unsafe {
            let (mut owner, mut acl, mut sd) = (null_mut(), null_mut(), null_mut());
            let code = GetNamedSecurityInfoW(
                text.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut sd,
            );
            if code != 0 {
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            let _sd = Allocation(sd);
            let (mut flags, mut rev, mut raw) = (0, 0, null_mut());
            if owner.is_null()
                || EqualSid(owner, sid) == 0
                || acl.is_null()
                || (*acl).AceCount != 1
                || GetSecurityDescriptorControl(sd, &mut flags, &mut rev) == 0
                || flags & SE_DACL_PROTECTED == 0
                || GetAce(acl, 0, &mut raw) == 0
            {
                return Err(denied());
            }
            let ace = raw.cast::<ACCESS_ALLOWED_ACE>();
            if (*ace).Header.AceType != 0
                || (*ace).Header.AceFlags != 3
                || (*ace).Mask != 0x1f01ff
                || EqualSid(std::ptr::addr_of_mut!((*ace).SidStart).cast(), sid) == 0
            {
                return Err(denied());
            }
            Ok(())
        }
    })
}

/// Protect a login with the current user's DPAPI key, without machine scope or UI.
pub fn protect(login: &[u8], context: &[u8]) -> io::Result<Vec<u8>> {
    dpapi(login, context, true)
}

/// Open only in the same user context with the same Store-specific entropy.
pub fn unprotect(ciphertext: &[u8], context: &[u8]) -> io::Result<Vec<u8>> {
    dpapi(ciphertext, context, false)
}

fn dpapi(input: &[u8], entropy: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    use std::ptr::null;
    use windows_sys::Win32::Security::Cryptography::*;
    fn blob(bytes: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
        if bytes.is_empty() || bytes.len() > 65536 {
            return Err(io::Error::other("invalid private login size"));
        }
        Ok(CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr().cast_mut(),
        })
    }
    let data = blob(input)?;
    let context = blob(entropy)?;
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: both input blobs are read-only despite Win32's mutable byte
    // pointer type. Their slices live through this synchronous call. No UI
    // pointers or description outputs are requested. On success DPAPI
    // transfers exactly cbData output bytes for one LocalFree.
    unsafe {
        let ok = if protect {
            CryptProtectData(
                &data,
                null(),
                &context,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &data,
                null_mut(),
                &context,
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let _output = Allocation(out.pbData.cast());
        if out.pbData.is_null() || out.cbData == 0 || out.cbData > 65536 {
            return Err(io::Error::other("invalid private login result"));
        }
        let bytes = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let result = bytes.to_vec();
        if !protect {
            for byte in bytes {
                std::ptr::write_volatile(byte, 0);
            }
        }
        Ok(result)
    }
}
