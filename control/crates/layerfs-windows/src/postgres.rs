//! Caller-side PostgreSQL selection. Schema and Branch operations use the
//! same persistence and project implementations as other platforms.
mod login;
use super::local::{hex, random, read, write_new, Home, Result};
use layerfs_daemon::windows::{identity, postgres, postgres_record};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{postgresql_access, PostgresHandles, StoreSelection};
use layerfs_project::store::{CreateRequest, ProjectApi};
use layerfs_protocol::{provision::windows::WindowsSetup, DaemonStore, StoreAuthority};
use layerfs_storage::StoragePolicy;
use layerfs_win32::{private, writer::Lane};
use login::Login;
use std::{fs, path::Path};

const SCHEMA: &str = "layerfs";
const LOGIN: &str = "login.dpapi";

fn context(name: &str, a: &StoreAuthority) -> Result<Vec<u8>> {
    let mut value = postgres_record(a)?;
    value.push(0);
    value.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    Ok(value)
}
pub(super) fn setup(path: &Path, name: &str, authority: StoreAuthority) -> Result<WindowsSetup> {
    let login = Login::open(&read(&path.join(LOGIN))?, &context(name, &authority)?)?;
    let store = DaemonStore::Postgres {
        url: login.resolved()?,
        schema: SCHEMA.into(),
        synchronous_commit: login.sync,
        authority,
    };
    Ok(WindowsSetup { store, local: None })
}

struct Existing {
    authority: StoreAuthority,
    ciphertext: Vec<u8>,
    login: Login,
}
fn existing(path: &Path, name: &str) -> Result<Option<Existing>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let (kind, authority) = identity(path)?;
    if kind != layerfs_protocol::StoreKind::Postgresql {
        return Err("name belongs to another Store type".into());
    }
    let ciphertext = read(&path.join(LOGIN))?;
    let login = Login::open(&ciphertext, &context(name, &authority)?)?;
    Ok(Some(Existing {
        authority,
        ciphertext,
        login,
    }))
}

fn unclaimed(home: &Home, name: &str, key: &[u8]) -> Result<()> {
    for other in home.stores()? {
        if name.eq_ignore_ascii_case(&other) {
            continue;
        }
        let path = home.store(&other)?;
        if path.join("pg-authority").try_exists()? && identity(&path)?.1.binding == key {
            return Err(format!("PostgreSQL Store already registered as {other}").into());
        }
    }
    Ok(())
}

/// Check one server and role. A dry run never installs a schema, record or login.
pub fn connect(
    home: &Home,
    name: &str,
    url: &str,
    user: Option<&str>,
    password: Option<&str>,
    sync: Option<&str>,
    dry_run: bool,
) -> Result<String> {
    let path = home.store(name)?;
    let prior = existing(&path, name)?;
    let login = Login::select(url, user, password, sync, prior.as_ref().map(|x| &x.login))?;
    let selection = postgres(login.resolved()?, SCHEMA.into(), &login.sync)?;
    let access = postgresql_access(&selection.url, SCHEMA)
        .map_err(|e| format!("PostgreSQL connection failed at {:?}", e.step()))?;
    if access.role != login.user || !access.missing.is_empty() {
        return Err("PostgreSQL role or Store privileges do not match".into());
    }
    let authority = if access.schema {
        let cursor = match &prior {
            Some(old) => old.authority.cursor_key,
            None => random()?,
        };
        let (binding, h) = PostgresHandles::attach_read_only(&selection, cursor)?;
        if prior
            .as_ref()
            .is_some_and(|old| old.authority.binding != binding)
        {
            return Err("cannot change a registered PostgreSQL Store binding".into());
        }
        let _ = layerfs_project::store::projects(&h.history)?;
        unclaimed(home, name, &binding)?;
        StoreAuthority {
            binding,
            cursor_key: cursor,
        }
    } else {
        if prior.is_some() {
            return Err("registered PostgreSQL Store schema is missing".into());
        }
        StoreAuthority {
            binding: random::<32>()?.to_vec(),
            cursor_key: random()?,
        }
    };
    let sync = selection.synchronous_commit.setting();
    if dry_run {
        return Ok(format!(
            "tested {name} postgresql schema={} synchronous_commit={sync}",
            if access.schema { "existing" } else { "absent" }
        ));
    }
    // Resolve, validate and seal before a possible remote schema change.
    let encrypted = login.seal(&context(name, &authority)?)?;
    if !access.schema {
        ProjectApi::new()
            .create_postgresql_store(CreateRequest {
                store: StoreSelection::Postgres(selection),
                policy: StoragePolicy::frozen_default(),
                catalog: HistoryCatalogConfig {
                    binding_key: authority.binding.clone(),
                    cursor_key: authority.cursor_key,
                    incarnation: 1,
                },
            })
            .map_err(|e| {
                format!("PostgreSQL schema creation failed, inspect before reconnecting: {e:?}")
            })?;
    }
    let state = if access.schema { "existing" } else { "created" };
    register(home, name, &path, &authority, &encrypted, prior.as_ref())
        .map_err(|e| format!("PostgreSQL schema {state}, inspect local registration: {e}"))?;
    Ok(format!(
        "connected {name} postgresql schema={state} synchronous_commit={sync}"
    ))
}

fn register(
    home: &Home,
    name: &str,
    path: &Path,
    authority: &StoreAuthority,
    encrypted: &[u8],
    prior: Option<&Existing>,
) -> Result<()> {
    // Never hold this short home lock across network I/O. A concurrent
    // connect may already have registered this binding or changed the login.
    let _lane = Lane::acquire(home.directory(), true)?.ok_or("home registration busy")?;
    unclaimed(home, name, &authority.binding)?;
    let nonce = hex(&random::<16>()?);
    if let Some(old) = prior {
        if identity(path)?
            != (
                layerfs_protocol::StoreKind::Postgresql,
                old.authority.clone(),
            )
            || read(&path.join(LOGIN))? != old.ciphertext
        {
            return Err("PostgreSQL registration changed during connect".into());
        }
        let temp = path.join(format!("login-{nonce}.tmp"));
        let dest = path.join(LOGIN);
        let mut file = fs::File::create_new(&temp)?;
        use std::io::Write;
        let written = file.write_all(encrypted);
        drop(file);
        if let Err(e) = written.and_then(|_| fs::rename(&temp, &dest)) {
            if let Err(clean) = fs::remove_file(&temp) {
                return Err(format!("{e}, removing staged login: {clean}").into());
            }
            return Err(e.into());
        }
        return Ok(());
    }
    if path.try_exists()? {
        return Err("Store name taken during connect".into());
    }
    let stage = home.directory().join(format!("pg-stage-{nonce}"));
    private::create(&stage)?;
    let result = (|| -> Result<()> {
        write_new(&stage.join("pg-authority"), &postgres_record(authority)?)?;
        write_new(&stage.join(LOGIN), encrypted)?;
        fs::rename(&stage, path)?;
        Ok(())
    })();
    if let Err(e) = result {
        for file in ["pg-authority", LOGIN] {
            if let Err(clean) = fs::remove_file(stage.join(file)) {
                if clean.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("{e}, removing staged {file}: {clean}").into());
                }
            }
        }
        if let Err(clean) = fs::remove_dir(&stage) {
            return Err(format!("{e}, removing stage: {clean}").into());
        }
        return Err(e);
    }
    Ok(())
}
