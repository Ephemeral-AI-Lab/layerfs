//! Spawn a long-lived host with only the explicit readiness and setup handles.
//! A captured PowerShell pipeline must see EOF as soon as the launcher exits.
use std::{
    fs::File,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT},
    Security::SECURITY_ATTRIBUTES,
    System::{Pipes::CreatePipe, Threading::*},
};

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: initialized once and dropped before its backing buffer.
        unsafe { DeleteProcThreadAttributeList(self.0) }
    }
}

/// A launcher retains only the parent ends. SMB needs no setup pipe.
pub struct Child {
    /// Child process identifier, for diagnostics only.
    pub pid: u32,
    /// Read the one readiness response from this handle.
    pub ready: File,
    /// Write private setup here and close it before reading readiness.
    pub setup: Option<File>,
}

/// Never search the current directory or PATH for a credential recipient.
pub fn daemon_path() -> io::Result<std::path::PathBuf> {
    use std::os::windows::fs::MetadataExt;
    let path = std::env::current_exe()?.with_file_name("layerfs-daemon.exe");
    let meta = path.symlink_metadata().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("paired layerfs-daemon.exe unavailable: {e}"),
        )
    })?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
        return Err(io::Error::other(
            "expected a regular sibling layerfs-daemon.exe",
        ));
    }
    Ok(path)
}

/// Start the native daemon with a private, single-use input pipe.
pub fn daemon(args: &[&str]) -> io::Result<Child> {
    launch(daemon_path()?, args, true)
}

/// SMB keeps its CLI coordinator and never receives the native Store setup.
pub fn host(args: &[&str]) -> io::Result<Child> {
    launch(std::env::current_exe()?, args, false)
}

fn pipe(child_reads: bool) -> io::Result<(File, File)> {
    let (mut input, mut output) = (null_mut(), null_mut());
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: on success CreatePipe transfers two distinct handles. Each
    // is adopted once and stays live through SetHandleInformation.
    unsafe {
        if CreatePipe(&mut input, &mut output, &security, 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        let reader = File::from_raw_handle(input);
        let writer = File::from_raw_handle(output);
        let parent = if child_reads { output } else { input };
        if SetHandleInformation(parent, HANDLE_FLAG_INHERIT, 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((reader, writer))
    }
}

fn launch(exe: std::path::PathBuf, args: &[&str], native: bool) -> io::Result<Child> {
    let application: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let mut command = String::from(if native { "layerfs-daemon" } else { "layerfs" });
    for arg in args {
        // All arguments are quoted. Embedded quotes and trailing backslashes
        // are outside the mount grammar and would require additional escaping.
        if arg.contains(['"', '\0', '\n', '\r']) || arg.ends_with('\\') {
            return Err(io::Error::other("invalid mount argument"));
        }
        command.push_str(" \"");
        command.push_str(arg);
        command.push('"');
    }
    let mut command: Vec<u16> = command.encode_utf16().chain([0]).collect();
    let (reader, writer) = pipe(false)?;
    let setup = native.then(|| pipe(true)).transpose()?;
    let mut inherit = vec![writer.as_raw_handle()];
    if let Some((read, _)) = &setup {
        inherit.push(read.as_raw_handle());
    }
    // SAFETY: only the child ends appear in the explicit handle list. The
    // owning Files, handle array, attributes and strings all outlive
    // CreateProcessW. Only on success do we own two PROCESS_INFORMATION handles.
    unsafe {
        let mut bytes = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let addr = buffer.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(addr, 1, 0, &mut bytes) == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = Attributes(addr);
        if UpdateProcThreadAttribute(
            attributes.0,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherit.as_ptr().cast(),
            size_of_val(inherit.as_slice()),
            null_mut(),
            null(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdOutput = writer.as_raw_handle();
        if let Some((read, _)) = &setup {
            startup.StartupInfo.hStdInput = read.as_raw_handle();
        }
        startup.lpAttributeList = attributes.0;
        let mut process = PROCESS_INFORMATION::default();
        if CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
            null(),
            null(),
            &startup.StartupInfo,
            &mut process,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        windows_sys::Win32::Foundation::CloseHandle(process.hThread);
        windows_sys::Win32::Foundation::CloseHandle(process.hProcess);
        Ok(Child {
            pid: process.dwProcessId,
            ready: reader,
            setup: setup.map(|(_, writer)| writer),
        })
    }
}
