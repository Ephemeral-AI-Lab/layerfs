//! A native daemon owns exactly one mounted Workspace until terminal unmount.
use super::{
    channel::{receive, reply},
    local::{hex, project, random, Directory, Result},
    Store,
};
use crate::{Mounted, Owner, OwnerConfig};
use layerfs_history::{CommitOutcome, WorkspaceId};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::store::{open::open_store_observed, CommitOptions, NamedBindRequest};
use layerfs_win32::private;
use layerfs_winfsp::Drive;
use std::{
    fs,
    io::Write,
    net::{Ipv4Addr, TcpListener},
    sync::Arc,
};

pub fn validate_point(path: &str) -> Result<()> {
    let point = std::path::Path::new(path);
    if path.len() == 2 && path.as_bytes()[0].is_ascii_alphabetic() && path.ends_with(':') {
        if std::path::Path::new(&format!("{path}\\")).try_exists()? {
            return Err("drive is already in use".into());
        }
    } else {
        if !point.is_absolute()
            || point.file_name().is_none()
            || point.try_exists()?
            || path.contains(['\n', '\r'])
        {
            return Err("expected a free drive letter or an absent absolute NTFS directory".into());
        }
        layerfs_win32::ntfs::local(point.parent().ok_or("missing parent")?)?;
    }
    Ok(())
}

pub(super) fn serve(home: &Directory, store: Store, request: super::Mount<'_>) -> Result<()> {
    let super::Mount {
        id,
        branch,
        name,
        path,
        options,
        origin,
    } = request;
    use super::Origin;
    let mut checkpoint = None;
    let previous = match origin {
        Origin::Fresh => None,
        Origin::Pending(nonce) => Some(super::recovery::claim(
            home,
            name,
            id,
            branch,
            nonce,
            options.tag(),
        )?),
        Origin::Committed { tag, nonce } => {
            Some(super::recovery::claim(home, name, id, branch, nonce, tag)?)
        }
        Origin::Checkpoint(token) => {
            checkpoint = Some(token);
            None
        }
    };
    validate_point(path)?;
    let endpoint = home.endpoint(name)?;
    let (_, project) = project(id)?;
    let kind = store.kind().as_str();
    let source = super::checkpoint::Source {
        home,
        id,
        branch,
        options,
        authority: store.cursor,
    };
    let saved = checkpoint
        .map(|token| source.verify(name, token))
        .transpose()?;
    let config = OwnerConfig::default();
    let opened = open_store_observed(
        store.selection,
        &store.binding,
        store.cursor,
        config.namespaces,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .map_err(|e| format!("open: {e:?}"))?;
    opened.prepare_mounts()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let mut listener = super::automatic::Listener::new(listener, options.auto_checkpoint)?;
    let secret = hex(&random::<64>()?);
    let workspace_id = random()?;
    let authority = WorkspaceId::from_authority(workspace_id)?;
    let dir = home
        .directory()
        .join(format!("overlay-{}", hex(&workspace_id)));
    private::create(&dir)?;
    let overlay = dir.join("overlay.sqlite");
    let owner = match Owner::start(&overlay, layerfs_overlay::ProfileConfig::default(), config) {
        Ok(owner) => owner,
        Err(error) => {
            // SQLite can create its template before failing to open it.
            let cleanup = (|| -> Result<()> {
                match fs::remove_file(&overlay) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    other => other?,
                }
                fs::remove_dir(&dir)?;
                Ok(())
            })();
            return finish(Err(error.into()), cleanup);
        }
    };
    let bound = opened.store.bind_named(
        owner.client(),
        NamedBindRequest {
            project: project.to_string(),
            branch: branch.to_string(),
            workspace: authority,
        },
    );
    let workspace = match bound {
        Ok(result) => Arc::new(result.workspace),
        Err(e) => {
            let cleanup = (|| -> Result<()> {
                owner.stop()?;
                fs::remove_file(overlay)?;
                fs::remove_dir(dir)?;
                Ok(())
            })();
            return finish(Err(format!("bind: {e:?}").into()), cleanup);
        }
    };
    let route = workspace.route();
    let mut mounted = None;
    let mut lease = None;
    let mut forced = false;
    let mut terminal = None;
    let replacing = previous.is_some();
    let mut registered = false;
    let mut attached = false;
    let run = (|| -> Result<()> {
        // Every failure after bind must close the Workspace, even before
        // a kernel mount or an owner lease has been acquired.
        let operation = workspace.operation()?;
        let root = operation.workspace().base()?.root().root_inode().serial();
        operation.workspace().prepare_serials(operation.ports())?;
        drop(operation);
        let mount = owner.client().kernel_mount(route, root)?;
        mounted = Some(mount);
        let boundary = lease
            .insert(super::recovery::lease(&dir, true)?)
            .try_clone()?;
        let old_dir = previous
            .as_ref()
            .filter(|_| matches!(origin, Origin::Pending(_)))
            .map(|prior| prior.dir.clone());
        if let Some(data) = saved {
            super::checkpoint::import(&owner, &workspace, data, boundary)?;
        } else {
            owner
                .client()
                .call(
                    route,
                    layerfs_store_service::ServiceClass::General,
                    None,
                    move |db| db.windows_start(boundary, old_dir.as_deref()),
                )
                // An attempted owner job can retain this fresh database. Preserve
                // its exact diagnostic but release the job before terminal teardown.
                .map_err(|failure| format!("initialize Windows overlay: {failure:?}"))?;
        }
        super::recovery::register(
            &endpoint,
            &dir,
            previous,
            format!(
                "{}\n{secret}\n{}\n{}\n{id}\n{branch}\n{path}",
                port,
                options.tag(),
                hex(&workspace_id)
            )
            .as_bytes(),
        )?;
        registered = true;
        let drive = Drive::start_at(
            path,
            &dir,
            Arc::new(Mounted(workspace.clone())),
            mount,
            root,
            options.fold,
            options.network,
        )?;
        attached = true;
        writeln!(
            std::io::stdout(),
            "OK host:{name} {path} {id} {branch} pid={}{}",
            std::process::id(),
            listener.status()
        )?;
        loop {
            let client = listener.accept(&drive, &source, &owner, &workspace)?;
            let Ok(packet) = receive(&client, &secret) else {
                continue;
            };
            let mut fields = packet.splitn(3, '\n');
            let (Some(verb), Some(caller), Some(message)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if verb == "force-discard" {
                terminal = Some(client);
                forced = true;
                drive.force();
                return Ok(());
            }
            if matches!(verb, "hardlink" | "symlink") {
                let result = message
                    .split_once('\t')
                    .ok_or_else(|| "expected target and new name".into())
                    .and_then(|(target, dest)| {
                        drive
                            .link(target, dest, verb == "symlink")
                            .map_err(Into::into)
                    });
                reply(client, result);
                continue;
            }
            let mut stop = false;
            let result = drive.idle(|| -> Result<String> {
                match verb {
                    "status" => {
                        let state = owner.client().state(route)?;
                        Ok(format!(
                            "host:{name} {path} {id} {branch} opens={} revision={} dirty_inodes={} dirty_entries={} base={} store={kind} daemon_pid={}{}",
                            drive.outstanding(), state.revision, state.dirty_inodes,
                            state.dirty_directory_entries, hex(&state.base_root),std::process::id(),listener.status()
                        ))
                    }
                    "checkpoint" => source.export(&owner,&workspace),
                    "commit" => commit(&workspace, caller, message),
                    "unmount" | "discard" => {
                        let state = owner.client().state(route)?;
                        if verb == "unmount" && (state.dirty_inodes != 0 ||
                            state.dirty_directory_entries != 0 || state.captured.is_some()) {
                            return Err("uncommitted changes, commit first or explicitly use --discard".into())
                        }
                        drive.seal();
                        stop = true;
                        Ok(String::new())
                    }
                    _ => Err("unsupported workspace operation".into())
                }
            });
            if stop {
                terminal = Some(client);
                return Ok(drive.stop()?);
            }
            reply(client, result);
        }
    })();
    // Drive::drop has joined the dispatcher. An error after attachment is
    // not permission to unlink the namespace or forget its registration.
    // A published recovery already owns pending edits, even if Windows
    // subsequently refuses the mount point before the drive attaches.
    let preserve = run.is_err() && (attached || (replacing && registered));
    let cleanup = (|| -> Result<()> {
        if let Some(mount) = mounted {
            owner.client().kernel_revoke(route, mount)?;
            if preserve {
                owner.client().call(
                    route,
                    layerfs_store_service::ServiceClass::General,
                    None,
                    move |db| db.windows_preserve_on_close(mount),
                )?;
            }
        }
        // Still release readers and the Store's mount intent on failure.
        workspace.close()?;
        drop(workspace);
        if !preserve {
            owner.client().retire_namespace(route.namespace())?;
        }
        drop(opened);
        // stop closes remaining connections without authorizing deletion.
        owner.stop()?;
        if preserve {
            return Ok(());
        }
        if registered {
            fs::remove_file(endpoint)?;
        }
        if let Some(file) = lease {
            drop(file);
            fs::remove_file(dir.join("owner.lock"))?;
        }
        fs::remove_file(overlay)?;
        fs::remove_dir(dir)?;
        Ok(())
    })();
    let finish = finish(run, cleanup).map(|()| {
        if forced {
            format!("forced discard host:{name}")
        } else {
            format!("unmounted host:{name} opens=0 lookups=0")
        }
    });
    if let Some(client) = terminal {
        reply(client, finish);
        Ok(())
    } else {
        finish.map(|_| ())
    }
}

fn finish(run: Result<()>, cleanup: Result<()>) -> Result<()> {
    match (run, cleanup) {
        (Err(original), Err(e)) => Err(format!("{original}; host cleanup failed: {e}").into()),
        (Err(original), _) => Err(original),
        (Ok(()), result) => result,
    }
}

fn commit(
    workspace: &layerfs_store_service::store::BoundWorkspace,
    caller: &str,
    message: &str,
) -> Result<String> {
    let result = workspace
        .commit_captured(&CommitOptions {
            message: (!message.is_empty()).then(|| message.to_string()),
            caller: Some(caller.to_string()),
            // Refuse a merge that would invalidate kernel-referenced cached data.
            writeback: true,
            ..Default::default()
        })
        .map_err(|e| format!("commit: {e:?}"))?;
    match result.history {
        Some(CommitOutcome::Committed { record, .. }) => {
            Ok(format!("committed {}", hex(&record.id.to_bytes())))
        }
        Some(CommitOutcome::UpToDate { head, .. }) => Ok(format!("up-to-date {head:?}")),
        None => Err("merge conflict, inspect the live workspace".into()),
    }
}
