//! One authenticated control channel per live SMB Workspace.
use super::{driver::Driver, store::Route, Options};
use crate::{
    channel::{receive, reply},
    local::{component, hex, project, random, read, write_new, Home, Result},
};
use std::{
    fs,
    io::Write,
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
};

/// Validate a control-plane path before joining it to the drive root.
pub fn relative(path: &str) -> Result<&str> {
    if path.contains([':', '\0'])
        || path
            .split(['/', '\\'])
            .any(|s| matches!(s, "" | "." | "..") || s.ends_with([' ', '.']))
    {
        return Err("expected a relative Workspace path".into());
    }
    Ok(path)
}

pub(crate) fn validate_token(token: &str) -> Result<()> {
    if !token
        .strip_prefix("lfs-")
        .is_some_and(|suffix| suffix.len() == 32 && suffix.bytes().all(|n| n.is_ascii_hexdigit()))
    {
        return Err("invalid SMB Workspace token".into());
    }
    Ok(())
}

struct Lease {
    directory: std::path::PathBuf,
    file: Option<fs::File>,
}
impl Lease {
    fn acquire(home: &Home, token: &str, resume: bool) -> Result<Self> {
        let directory = home.directory().join(format!("lease-{token}"));
        if !resume {
            layerfs_win32::private::create(&directory)?;
        }
        layerfs_win32::private::check(&directory)?;
        let file = Some(crate::recovery::lease(&directory, !resume)?);
        Ok(Self { directory, file })
    }
    fn release(mut self) -> Result<()> {
        drop(self.file.take());
        fs::remove_file(self.directory.join("owner.lock"))?;
        fs::remove_dir(self.directory)?;
        Ok(())
    }
}
pub fn serve(
    home: &Home,
    id: &str,
    branch: &str,
    name: &str,
    path: &str,
    opts: Options,
    resume: Option<&str>,
) -> Result<()> {
    opts.check()?;
    super::drive_letter(path)?;

    let (store, _) = project(id)?;
    component(branch)?;
    let endpoint = home.endpoint(name)?;
    let route = Route::load(home, store)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let key = hex(&random::<64>()?);
    let token = match resume {
        Some(previous) => {
            validate_token(previous)?;
            previous.to_string()
        }
        None => format!("lfs-{}", hex(&random::<16>()?)),
    };
    let version = if opts.fold { "smb2i" } else { "smb2" };
    let registration = format!(
        "{}\n{key}\n{version}\n{token}\n{id}\n{branch}\n{path}",
        listener.local_addr()?.port()
    );
    let lease = Lease::acquire(home, &token, resume.is_some())?;
    if resume.is_some() {
        let current = String::from_utf8(read(&endpoint)?)?;
        let fields = current.split('\n').collect::<Vec<_>>();
        if fields.len() != 7
            || fields[2..6] != [version, &token, id, branch]
            || opts.reader != "-"
            || opts.writer != "-"
        {
            return Err("SMB registration changed".into());
        }
    }
    if let Err(e) = layerfs_daemon::windows::validate_point(path) {
        if resume.is_none() {
            lease.release()?;
        }
        return Err(e);
    }
    let call = |verb: &str, extra: &[&str]| {
        let mut args = vec![token.as_str()];
        args.extend_from_slice(extra);
        route.run("windows_smb_owner", verb, &args)
    };
    if resume.is_some() {
        call("resume", &[id, branch])?;
        Driver::clear_stopped(home, &token)?;
    } else {
        if let Err(e) =
            crate::recovery::register(&endpoint, &lease.directory, None, registration.as_bytes())
        {
            lease.release()?;
            return Err(e);
        }
        let expected = format!("host:{token}");
        let unconfirmed = |reason: &str| {
            format!("mount unconfirmed, preserve host:{name} and inspect WSL {expected}: {reason}")
        };
        let response = call("mount", &[id, branch]).map_err(|e| unconfirmed(&e.to_string()))?;
        if let Some(reason) = response.strip_prefix(&format!("refused {expected} ")) {
            // The bridge checked a definite lookup refusal and removed
            // only the empty WSL directories it just made. Check our own
            // registration while we still hold this mount's writer lease.
            let cleanup = (|| -> Result<()> {
                if read(&endpoint)? != registration.as_bytes() {
                    return Err("SMB registration changed".into());
                }
                fs::remove_file(&endpoint)?;
                lease.release()
            })();
            return match cleanup {
                Ok(()) => Err(reason.to_owned().into()),
                Err(e) => Err(format!("{reason}, SMB cleanup failed: {e}").into()),
            };
        }
        if response != expected {
            return Err(unconfirmed("unexpected mount response").into());
        }
    }
    let (driver, details) =
        match Driver::start(home, &route, &token, path, &opts, listener.local_addr()?) {
            Ok(server) => server,
            Err(e) if resume.is_some() => {
                return Err(format!("SMB reconnect failed, WSL host:{token} preserved: {e}").into())
            }
            Err(e) => {
                // The mapping never became ready. Normal unmount preserves any
                // unexpected writes and the endpoint on failure.
                if let Err(cleanup) = call("unmount", &[]) {
                    return Err(format!("{e}, WSL host:{token} preserved: {cleanup}").into());
                }
                fs::remove_file(&endpoint)?;
                lease.release()?;
                return Err(e);
            }
        };
    if resume.is_some() {
        // Publish a fresh handshake only after the old lease and the live
        // FUSE mount have both been verified and SMB is ready.
        let tmp = lease
            .directory
            .join(format!("endpoint-{}", hex(&random::<8>()?)));
        write_new(&tmp, registration.as_bytes())?;
        fs::rename(&tmp, &endpoint)?;
    }
    let mut driver = Some(driver);
    let mut close_failed = false;
    let identity = format!(
        "host:{name} {path} {id} {branch} backend=smb pid={} {details} resumed={}",
        std::process::id(),
        resume.is_some()
    );
    writeln!(std::io::stdout(), "OK {identity}")?;
    loop {
        let (client, _) = listener.accept()?;
        if driver.as_ref().is_some_and(Driver::stopped) {
            // The endpoint stays for explicit recovery. No Linux unmount.
            return Ok(());
        }
        let Ok(packet) = receive(&client, &key) else {
            continue;
        };
        let mut fields = packet.splitn(3, '\n');
        let (Some(verb), Some(caller), Some(msg)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let mut done = false;
        let outcome = (|| -> Result<String> {
            if close_failed && verb != "status" {
                return Err(format!("SMB shutdown unconfirmed, inspect WSL host:{token}").into());
            }
            match verb {
                "status" => Ok(format!(
                    "{identity} connected={} close_failed={close_failed} {}",
                    driver.is_some(),
                    call("status", &[])?
                )),
                "link-info" | "links" => call(verb, &[relative(msg)?]),
                "chmod" => {
                    let (mode, file) = msg.split_once('\t').ok_or("expected mode and path")?;
                    call("chmod", &[relative(file)?, mode])
                }
                "symlink" => Err("workspace symlink is WinFsp only".into()),
                "checkpoint" => Err("workspace checkpoint is WinFsp only".into()),
                "hardlink" => {
                    if driver.is_none() {
                        return Err("SMB disconnected".into());
                    }
                    let (src, dst) = msg.split_once('\t').ok_or("expected two paths")?;
                    let root = PathBuf::from(format!(r"{path}\"));
                    fs::hard_link(root.join(relative(src)?), root.join(relative(dst)?))?;
                    Ok("linked".into())
                }
                "commit" => {
                    if let Some(d) = &mut driver {
                        d.idle()?;
                    }
                    route.run(caller, "commit", &[&token, msg])
                }
                "unmount" | "discard" | "force-discard" => {
                    if verb == "unmount" && !call("status", &[])?.starts_with("dirty=0 ") {
                        return Err("uncommitted changes, Commit or use --discard".into());
                    }
                    // A handle can open while WSL reports the dirty state.
                    // Check it last. Linux still decides the final unmount.
                    if verb != "force-discard" {
                        if let Some(d) = &mut driver {
                            d.idle()?;
                        }
                    }
                    if let Some(d) = driver.take() {
                        if let Err(e) = d.close() {
                            close_failed = true;
                            return Err(format!(
                                "SMB shutdown unconfirmed, WSL host:{token} preserved: {e}"
                            )
                            .into());
                        }
                    }
                    call(
                        if verb == "unmount" {
                            "unmount"
                        } else {
                            "discard"
                        },
                        &[],
                    )?;
                    done = true;
                    fs::remove_file(&endpoint)?;
                    Ok(format!("unmounted host:{name} backend=smb"))
                }
                _ => Err("unsupported SMB workspace operation".into()),
            }
        })();
        reply(client, outcome);
        if done {
            return lease.release();
        }
    }
}
