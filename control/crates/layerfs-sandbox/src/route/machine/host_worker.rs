//! Host worker Workspace execution on the real home (#381): forwards the
//! caller's default environment on `Call::Exec`, and runs `sandbox.host`
//! inside the host worker sharing its single `Route::Host` open-Store owner
//! and `HOST_WORKER` lease with Store calls.
use super::call::Call;
use super::frame::Sent;
use super::send::{host_args, in_scope, Local, RunRoot};
use crate::deploy::{self, Side};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::open::args::PgSelection;
use layerfs_store::admin::record::store::StoreRecord;
use std::path::Path;

/// Forwards the CLI caller's default `PATH`, `RUSTUP_HOME`, `CARGO_HOME`, and
/// `GIT_CONFIG_GLOBAL` explicitly on `Call::Exec` before any `--env` entries
/// so the host worker stays independent of caller environment (#381).
#[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
pub(super) fn attach_caller_env(call: &mut Call) -> Result<(), layerfs_protocol::sdk::SdkRefusal> {
    let Call::Exec { env, .. } = call else {
        return Ok(());
    };
    let has = |key: &str| {
        env.iter()
            .any(|entry| entry.split_once('=').is_some_and(|(name, _)| name == key))
    };
    let mut defaults = Vec::new();
    let push_var = |out: &mut Vec<String>,
                    name: &str,
                    value: std::ffi::OsString|
     -> Result<(), layerfs_protocol::sdk::SdkRefusal> {
        let text = value.into_string().map_err(|_| {
            layerfs_home::reply::outcome::refused(
                "InvalidInput",
                format!("{name} is not valid UTF-8 for host worker exec"),
            )
        })?;
        if text.contains('\0') {
            return Err(layerfs_home::reply::outcome::refused(
                "InvalidInput",
                format!("{name} contains a NUL byte"),
            ));
        }
        out.push(format!("{name}={text}"));
        Ok(())
    };
    if !has("PATH") {
        push_var(
            &mut defaults,
            "PATH",
            crate::spawn::search_path::host_search_path(),
        )?;
    }
    for (name, value) in crate::backend::process::instance::exec::user_environment() {
        if !has(name) {
            push_var(&mut defaults, name, value)?;
        }
    }
    if !defaults.is_empty() {
        defaults.append(env);
        *env = defaults;
    }
    Ok(())
}

struct PgWipe {
    postgresql: Option<PgSelection>,
    others: Vec<(String, StoreRecord, Option<PgSelection>)>,
}

impl Drop for PgWipe {
    fn drop(&mut self) {
        if let Some(url) = self.postgresql.as_mut().and_then(|p| p.url.take()) {
            layerfs_home::secret::wipe::text(url);
        }
        for (_, _, pg) in &mut self.others {
            if let Some(url) = pg.as_mut().and_then(|p| p.url.take()) {
                layerfs_home::secret::wipe::text(url);
            }
        }
    }
}

/// Runs a host Workspace operation inside the host worker against the real
/// `home`, sharing the worker's single `Route::Host` open-Store owner and
/// `HOST_WORKER` lease with Store calls (#381). PostgreSQL URLs come from the
/// caller only and are wiped on drop.
#[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
pub fn in_host_worker(
    home: &Path,
    sent: Sent,
    _events: &mut dyn FnMut(SdkValue),
    runner: Local,
) -> Outcome {
    let Sent {
        call,
        message,
        sandbox,
        store,
        project,
        store_record,
        project_record: _,
        choice,
        postgresql,
        reach_hint,
        others,
        scope,
    } = sent;
    let mut pg_guard = PgWipe { postgresql, others };
    if let Some(scope) = &scope {
        in_scope(home, sandbox.as_deref(), &call, scope)?;
    }
    let op = call.op();
    let (store, project) = (store.as_str(), project.as_str());
    let named = !store.is_empty();
    if named {
        layerfs_home::names::StoreName::parse(store)?;
    }
    if !project.is_empty() {
        layerfs_home::names::ProjectName::parse(project)?;
    }
    let record = if named {
        StoreRecord::read(home, store)?
    } else {
        None
    };
    if named && record.is_none() {
        return Err(layerfs_home::reply::outcome::refused(
            "NoSuchStore",
            format!("no Store named {store}"),
        ));
    }
    if let Some(record) = &record {
        record.unblocked()?;
    }
    let how = deploy::resolve(&Side::Home(home), &choice)?;
    if op.asks_daemon_only() {
        let mut host = host_args(
            home,
            (store, project, record.as_ref()),
            None,
            how,
            (sandbox, message),
            RunRoot::AsFound,
        )?;
        layerfs_home::log::trace::step("host_args");
        host.others = pg_guard.others.drain(..).collect();
        return runner(host, call);
    }
    let mut host = host_args(
        home,
        (
            store,
            project,
            record.as_ref().or(named.then_some(&store_record)),
        ),
        None,
        how,
        (sandbox, message),
        RunRoot::Made,
    )?;
    host.postgresql = pg_guard.postgresql.take();
    host.reach_hint = reach_hint;
    host.others = pg_guard.others.drain(..).collect();
    layerfs_home::log::trace::step("host_args");
    runner(host, call)
}
