//! Spawn a long-lived host with only its readiness pipe inherited.
//! A captured PowerShell pipeline must see EOF as soon as the launcher exits.
use std::{
    fs::File,
    io,
    os::windows::{ffi::OsStrExt, io::FromRawHandle},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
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

/// Launch this binary with simple text arguments and return its PID and stdout.
pub fn host(args: &[&str]) -> io::Result<(u32, File)> {
    let exe = std::env::current_exe()?;
    let application: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let mut command = String::from("layerfs");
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
    let (mut input, mut output) = (null_mut(), null_mut());
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: CreatePipe transfers two distinct handles. The explicit
    // inheritance list pins only output. CreateProcess copies the command,
    // attribute list and handles before these local buffers go out of scope.
    unsafe {
        if CreatePipe(&mut input, &mut output, &security, 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        let reader = File::from_raw_handle(input);
        let _writer = File::from_raw_handle(output);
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
            std::ptr::from_ref(&output).cast(),
            size_of_val(&output),
            null_mut(),
            null(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdOutput = output;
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
        Ok((process.dwProcessId, reader))
    }
}
