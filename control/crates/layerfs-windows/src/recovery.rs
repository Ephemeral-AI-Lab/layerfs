//! Inspect a private registration and request exactly one explicit recovery.
use super::local::{component, project, read, Home, Result};
pub(crate) use layerfs_daemon::windows::recovery::{lease, register};
use layerfs_daemon::windows::Origin;
pub fn recover(home: &Home, workspace: &str, point: Option<&str>, pending: bool) -> Result<String> {
    let name = workspace
        .strip_prefix("host:")
        .ok_or("expected host:NAME")?;
    let endpoint = home.endpoint(name)?;
    let raw = read(&endpoint)?;
    let record = std::str::from_utf8(&raw)?;
    let parts: Vec<_> = record.split('\n').collect();
    let [_, key, version, nonce, id, branch, original] = parts.as_slice() else {
        return Err("unknown recovery record, preserve it for inspection".into());
    };
    if matches!(*version, "smb2" | "smb2i") {
        if !pending {
            return Err("use --pending to reconnect to the live WSL Workspace".into());
        }
        component(branch)?;
        project(id)?;
        super::smb::validate_token(nonce)?;
        return super::channel::launch_host(
            name,
            &[
                "__smb-resume",
                id,
                branch,
                name,
                point.unwrap_or(original),
                version,
                nonce,
            ],
        );
    }
    if *version == "smb1" {
        return Err("SMB uses a Linux Workspace. Preserve the registration and inspect the WSL home. WinFsp recovery is unavailable.".into());
    }
    if key.len() != 128 || nonce.len() != 64 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid owner identity".into());
    }
    let options = if *version == "v2" {
        super::MountOptions::default()
    } else {
        super::MountOptions::from_tag(version)
            .ok_or("unknown recovery record, preserve it for inspection")?
    };
    options.validate(point.unwrap_or(original))?;
    project(id)?;
    component(branch)?;
    let origin = if pending {
        if *version == "v2" {
            return Err("this registration has no recovery boundary".into());
        }
        Origin::Pending(nonce)
    } else {
        Origin::Committed {
            tag: version,
            nonce,
        }
    };
    let mounted = super::channel::launch(
        home,
        id,
        branch,
        name,
        point.unwrap_or(original),
        origin,
        options,
    )?;
    if pending {
        Ok(format!(
            "{mounted} restored uncommitted overlay; preserved overlay-{nonce}"
        ))
    } else {
        let dir = home.directory().join(format!("overlay-{nonce}"));
        Ok(format!("{mounted} recovered from committed Branch head; uncommitted data not restored; preserved {}",dir.display()))
    }
}
