use layerfs_daemon::{Mounted, Owner, OwnerConfig};
use layerfs_history::{CommitOutcome, WorkspaceId};
use layerfs_persistence::{PostgresSelection, StoreSelection};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::store::{open::open_store_observed, BindRequest, CommitOptions};
use layerfs_winfsp::Drive;
use std::{
    io::{BufRead, Write},
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub fn run(
    selection: PostgresSelection,
    schema: &str,
    cursor: [u8; 32],
) -> Result<(), Box<dyn std::error::Error>> {
    let letter = std::env::args()
        .nth(2)
        .filter(|s| s.len() == 1)
        .and_then(|s| s.chars().next())
        .ok_or("drive letter required")?;
    let start = Instant::now();
    let config = OwnerConfig::default();
    let opened = open_store_observed(
        StoreSelection::Postgres(selection),
        schema.as_bytes(),
        cursor,
        config.namespaces,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .map_err(|e| format!("open: {e:?}"))?;
    opened.prepare_mounts()?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("layerfs-1217-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let owner = Owner::start(
        &dir.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        config,
    )?;
    let mut id = [17u8; 32];
    id[..16].copy_from_slice(&stamp.to_le_bytes());
    let workspace = Arc::new(
        opened
            .store
            .bind(
                owner.client(),
                BindRequest {
                    branch: super::branch(),
                    workspace: WorkspaceId::from_authority(id)?,
                },
            )
            .map_err(|e| format!("bind: {e:?}"))?
            .workspace,
    );
    let operation = workspace.operation()?;
    let root = operation.workspace().base()?.root().root_inode().serial();
    operation.workspace().prepare_serials(operation.ports())?;
    drop(operation);
    let route = workspace.route();
    let mount = owner.client().kernel_mount(route, root)?;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let drive = Drive::start(letter, Arc::new(Mounted(workspace.clone())), mount, root)?;
        println!("READY {letter}: mount_ns={}", start.elapsed().as_nanos());
        std::io::stdout().flush()?;
        for command in std::io::stdin().lock().lines() {
            match command?.as_str() {
                "commit" => {
                    drive.check()?;
                    let now = Instant::now();
                    let result = workspace
                        .commit_captured(&CommitOptions {
                            message: Some("WinFsp native write and rename".into()),
                            caller: Some("winfsp_spike".into()),
                            ..Default::default()
                        })
                        .map_err(|e| format!("commit: {e:?}"))?;
                    let elapsed = now.elapsed().as_nanos();
                    match result.history {
                        Some(CommitOutcome::Committed { record, .. }) => {
                            println!("COMMITTED commit_ns={elapsed} id={:?}", record.id)
                        }
                        _ => return Err("no new commit".into()),
                    }
                    std::io::stdout().flush()?;
                }
                "unmount" => return Ok(drive.stop()?),
                _ => return Err("expected commit or unmount".into()),
            }
        }
        Err("control input closed before unmount".into())
    })();
    owner.client().kernel_revoke(route, mount)?;
    workspace.close()?;
    drop(workspace);
    owner.client().retire_namespace(route.namespace())?;
    drop(opened);
    owner.stop()?;
    std::fs::remove_file(dir.join("overlay.sqlite"))?;
    std::fs::remove_dir(&dir)?;
    result?;
    println!("UNMOUNTED opens=0 lookups=0");
    Ok(())
}
