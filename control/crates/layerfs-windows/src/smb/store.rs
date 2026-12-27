//! An SMB Store belongs to one WSL home. Only its route lives on Windows.
use crate::local::{component, hex, project, random, read, write_new, Home, Result};
use layerfs_win32::private;
use std::{
    env,
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

pub struct Setup {
    pub acl: bool,
    pub distro: String,
    pub user: String,
    pub cli: String,
    pub image: String,
}

pub(crate) struct Route {
    pub acl: bool,
    pub distro: String,
    pub user: String,
    pub cli: String,
    pub key: String,
}

pub(crate) fn process(binary: &str) -> Result<Command> {
    let (var, path) = match binary {
        "wsl" => ("SystemRoot", r"System32\wsl.exe"),
        "pwsh" => ("ProgramFiles", r"PowerShell\7\pwsh.exe"),
        _ => return Err("unknown runtime".into()),
    };
    let root = env::var_os(var).ok_or("missing Windows installation path")?;
    let mut cmd = Command::new(Path::new(&root).join(path));
    cmd.creation_flags(0x08000000).stdin(Stdio::null());
    Ok(cmd)
}

pub(crate) fn once(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    if !out.status.success() {
        let err = diagnostic(&out.stderr);
        let message = diagnostic(&out.stdout);
        return Err(format!("SMB runtime {}: {err} {message}", out.status).into());
    }
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}

// wsl.exe can write its own failure to stdout in UTF-16LE without a
// BOM. Only interpret diagnostic text this way, never a protocol reply.
fn diagnostic(bytes: &[u8]) -> String {
    if bytes.len() % 2 == 0
        && (bytes.starts_with(&[0xff, 0xfe]) || bytes.windows(8).any(|s| s == b"W\0s\0l\0/\0"))
    {
        let words = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        if let Ok(message) = String::from_utf16(&words) {
            return message.trim_start_matches('\u{feff}').trim().to_owned();
        }
    }
    String::from_utf8_lossy(bytes).trim().to_owned()
}

impl Route {
    pub fn load(home: &Home, name: &str) -> Result<Self> {
        let path = home.store(name)?;
        if !has_route(home, name)? {
            return Err("expected an SMB Store owned by WSL".into());
        }
        let bytes = read(&path.join("smb-route"))?;
        let fields = std::str::from_utf8(&bytes)?.split('\n').collect::<Vec<_>>();
        let [version @ ("smb1" | "smb-acl1"), distro, user, cli, key] = fields.as_slice() else {
            return Err("invalid SMB route".into());
        };
        if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid SMB home".into());
        }
        Ok(Self {
            acl: *version == "smb-acl1",
            distro: component(distro)?.into(),
            user: component(user)?.into(),
            cli: cli.to_string(),
            key: key.to_string(),
        })
    }

    pub fn run(&self, caller: &str, verb: &str, args: &[&str]) -> Result<String> {
        let mut cmd = process("wsl")?;
        cmd.args([
            "-d",
            &self.distro,
            "-u",
            &self.user,
            "--exec",
            "/usr/bin/python3",
            "-I",
            "-c",
            include_str!("bridge.py"),
            &self.cli,
            &self.key,
            caller,
            if self.acl { "nt" } else { "share" },
            verb,
        ])
        .args(args);
        once(&mut cmd)
    }
}

pub fn create(home: &Home, name: &str, setup: Setup, caller: &str) -> Result<String> {
    let path = home.store(name)?;
    component(&setup.distro)?;
    component(&setup.user)?;
    if (!setup.cli.is_empty() && !setup.cli.starts_with('/'))
        || setup.cli.contains(['\r', '\n', ':'])
        || setup.image.is_empty()
        || setup.image.starts_with('-')
    {
        return Err("invalid WSL CLI directory or Docker image".into());
    }
    let route = Route {
        acl: setup.acl,
        distro: setup.distro,
        user: setup.user,
        cli: setup.cli,
        key: hex(&random::<16>()?),
    };
    private::create(&path)?;
    private::check(&path)?;
    let record = format!(
        "{}\n{}\n{}\n{}\n{}",
        if route.acl { "smb-acl1" } else { "smb1" },
        route.distro,
        route.user,
        route.cli,
        route.key
    );
    write_new(&path.join("smb-pending"), record.as_bytes())?;
    let outcome = route.run(caller, "create", &[&setup.image, name])?;
    std::fs::rename(path.join("smb-pending"), path.join("smb-route"))?;
    Ok(outcome)
}

pub fn has_route(home: &Home, name: &str) -> Result<bool> {
    let path = home.store(name)?;
    if !path.try_exists()? {
        return Ok(false);
    }
    private::check(&path)?;
    if path.join("smb-pending").try_exists()? {
        return Err("incomplete SMB Store creation, inspect the private Store record".into());
    }
    let smb = path.join("smb-route").try_exists()?;
    if smb {
        for file in ["authority", "pg-authority", "store.sqlite", "login.dpapi"] {
            if path.join(file).try_exists()? {
                return Err("ambiguous SMB and native Store records".into());
            }
        }
    }
    Ok(smb)
}

pub fn initialize(
    home: &Home,
    id: &str,
    source: &Path,
    branch: &str,
    caller: &str,
) -> Result<String> {
    let (store, _) = project(id)?;
    component(branch)?;
    if branch == "main" {
        return Err("main is reserved".into());
    }
    let source = std::path::absolute(source)?;
    layerfs_win32::ntfs::local(&source)?;
    if home
        .directory()
        .canonicalize()?
        .starts_with(source.canonicalize()?)
    {
        return Err("source must not contain the Windows home".into());
    }
    Route::load(home, store)?.run(
        caller,
        "init",
        &[id, source.to_str().ok_or("expected Unicode path")?, branch],
    )
}
pub fn fork(home: &Home, id: &str, branch: &str, from: &str, caller: &str) -> Result<String> {
    let (store, _) = project(id)?;
    Route::load(home, store)?.run(caller, "fork", &[id, component(branch)?, component(from)?])
}
pub fn doctor(home: &Home, name: &str, caller: &str) -> Result<String> {
    let route = Route::load(home, name)?;
    let status = route.run(caller, "doctor", &[name])?;
    Ok(format!(
        "backend=smb distro={} user={} file-acls={} {status}",
        route.distro, route.user, route.acl
    ))
}
