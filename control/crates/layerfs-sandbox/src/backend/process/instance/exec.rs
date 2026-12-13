//! One ordinary command to its end in a local Sandbox: the command identity,
//! the Workspace directory, a search path (on macOS this process's own), and
//! the caller's toolchain, Git, npm/pnpm and SSH agent locations (`RUSTUP_HOME`,
//! `CARGO_HOME`, `GIT_CONFIG_GLOBAL`, `npm_config_userconfig`,
//! `npm_config_cache`, `npm_config_cache_dir`, `SSH_AUTH_SOCK`, plus
//! `npm_config_store_dir` when set in the caller/host environment, and a
//! global `pnpm/rc` fallback in the Sandbox's `tmp/` so project `.npmrc` keeps
//! precedence over host defaults); nothing else of this process's
//! environment, no shell of its own and no implicit timeout. Each command
//! leads a process group of its own, named in the Sandbox until it is empty,
//! so what it leaves running ends with the Sandbox.
use super::handle::Sandbox;
use crate::backend::process::instance::groups;
use crate::runtime::stop::{ExecSlot, Stop};
use crate::spawn::search_path::host_search_path;
use crate::spawn::streams;
use crate::{ExecExit, ExecRequest, RuntimeError, WireFailure};
use layerfs_os::process::{self, LocalProcess};
use nix::sys::signal::{killpg, Signal};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

static PNPM_RC_SEQ: AtomicUsize = AtomicUsize::new(0);

impl Sandbox {
    /// [`Sandbox::run_in`] with no slot to tell its stop handle to.
    pub fn run(
        &self,
        request: &ExecRequest,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        self.run_in(request, None, stdout, stderr)
    }

    /// Runs `request` once while this Sandbox's daemon runs: as its uid/gid
    /// with no supplementary groups, in its directory, its stdout and stderr
    /// streamed to the sinks while the root runs and for at most
    /// [`crate::spawn::POST_EXIT_DRAIN`] after the root exits (closing open
    /// pipes with `output_held: true` at the limit). A sink failure closes the
    /// command's pipes, still waits for the root exit, and returns the sink's
    /// error. Its standard input is the request's bytes, fed while the root
    /// runs and closed on root exit, or `/dev/null` with none. The exit
    /// code is 128 + the signal for a command a signal ended, as the Engine
    /// reports it; the process id is diagnostic only. A `slot` is told the
    /// command's stop handle, its process group and leader, before its
    /// output is read; a slot that fails ends the group at once. One that
    /// refuses it as interrupted (a cancel came first) lets the command run
    /// on to that end, which its exit code then reports. The thread that
    /// waits for the command is admitted before the command starts: one the
    /// OS refuses is the error, with nothing launched.
    pub fn run_in(
        &self,
        request: &ExecRequest,
        mut slot: Option<ExecSlot<'_>>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> Result<ExecExit, Box<WireFailure>> {
        check(request).map_err(|cause| self.failure(cause))?;
        self.live()?;
        sync_sandbox_pnpm_rc(&self.tmp(), &request.environment).map_err(|error| self.io(error))?;
        let mut command = Command::new(&request.arguments[0]);
        command
            .args(&request.arguments[1..])
            .env_clear()
            .env("PATH", host_search_path())
            .envs(user_environment(request))
            .current_dir(Path::new(&request.directory))
            // std drops supplementary groups (setgroups 0) when it sets a uid as root
            .uid(request.identity.uid)
            .gid(request.identity.gid)
            .process_group(0)
            .stdin(match request.stdin {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for entry in &request.environment {
            if let Some((name, value)) = entry.split_once('=') {
                command.env(name, value);
            }
        }
        // the waiter is admitted before the command starts: a thread the OS
        // refuses launches nothing
        let waiter = streams::Waiter::admit().map_err(|error| self.io(error))?;
        let mut child = command.spawn().map_err(|error| {
            let mut failure = self.io(error);
            failure.attempted = true;
            failure
        })?;
        let pid = child.id();
        // launched: a failure from here ends the group it leads, once; one
        // left unnamed would outlive the Sandbox
        let ended = |mut child: Child, error: io::Error| {
            if let Ok(group) = process::pid(pid) {
                let _ = killpg(group, Signal::SIGKILL);
            }
            let _ = child.wait();
            let mut failure = self.io(error);
            failure.attempted = true;
            failure
        };
        // named before anything is waited for: the leader is not reaped
        // before the wait below, so it is observable even once it exited
        let named = LocalProcess::observe(pid)
            .and_then(|leader| groups::name(self.directory(), leader).map(|()| leader));
        let told = match (&named, slot.as_mut()) {
            (Ok(leader), Some(slot)) => (slot.spawned)(&Stop::Group {
                pgid: pid,
                leader: *leader,
            }),
            _ => Ok(()),
        };
        let leader = match (named, told) {
            (Ok(leader), Ok(())) => leader,
            // a cancel came before the handle was told: the command ends
            // here and runs on to that end, which its exit reports
            (Ok(leader), Err(error)) if error.kind() == io::ErrorKind::Interrupted => {
                if let Ok(group) = process::pid(pid) {
                    let _ = killpg(group, Signal::SIGKILL);
                }
                leader
            }
            (Err(error), _) | (_, Err(error)) => return Err(ended(child, error)),
        };
        let input = child.stdin.take().map(streams::Input::Pipe);
        let driven = match waiter.prepare(&input, &mut child) {
            Ok(()) => waiter
                .drive(child, input, request.stdin.as_deref(), stdout, stderr)
                .map_err(|error| {
                    let mut failure = self.io(error);
                    failure.attempted = true;
                    failure
                }),
            Err(error) => Err(ended(child, error)),
        };
        // a name left behind is harmless: its group is checked again when ended
        let _ = groups::forget_if_empty(self.directory(), leader);
        let driven = driven?;
        let status = driven.status;
        let code = status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .ok_or_else(|| self.invalid("local command exit status"))?;
        Ok(ExecExit {
            code,
            pid: Some(pid),
            stdout_bytes: driven.stdout_bytes,
            stderr_bytes: driven.stderr_bytes,
            output_held: driven.output_held,
        })
    }
}

/// The Engine's own checks of an ordinary command.
fn check(request: &ExecRequest) -> Result<(), RuntimeError> {
    request.identity.check()?;
    if request.arguments.is_empty()
        || request.arguments[0].is_empty()
        || !Path::new(&request.directory).is_absolute()
        || (request.arguments.iter())
            .chain(&request.environment)
            .chain(std::iter::once(&request.directory))
            .any(|v| v.as_bytes().contains(&0))
    {
        return Err(RuntimeError::Protocol("ordinary command fields"));
    }
    if (request.environment.iter()).any(|v| !v.contains('=') || v.starts_with('=')) {
        return Err(RuntimeError::Protocol("ordinary environment field"));
    }
    Ok(())
}

/// Parsed `store-dir` entry from an npm/pnpm ini rc file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RcStoreDir {
    /// Kept as written (absolute or project-relative).
    Literal(OsString),
    /// A `~/...` path expanded against the caller's real `HOME`.
    Expanded(OsString),
}

/// The caller's toolchain, Git, npm/pnpm and SSH agent locations, when
/// present, so a command whose `HOME` is the Sandbox's scratch directory still
/// sees them unless the caller's environment or the request sets its own.
fn user_environment(request: &ExecRequest) -> Vec<(&'static str, OsString)> {
    let request_environment = &request.environment;
    let home = non_empty_env("HOME").map(PathBuf::from);
    let existing = |path: PathBuf| path.exists().then(|| path.into_os_string());
    let mut vars = Vec::new();
    let mut push = |name: &'static str, value: Option<OsString>| {
        if !request_sets(request_environment, name) {
            if let Some(value) = value {
                vars.push((name, value));
            }
        }
    };
    for (name, subdir) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
        let value =
            non_empty_env(name).or_else(|| home.as_ref().and_then(|h| existing(h.join(subdir))));
        push(name, value);
    }
    let xdg_config = non_empty_env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let git_config = non_empty_env("GIT_CONFIG_GLOBAL")
        .or_else(|| home.as_ref().and_then(|h| existing(h.join(".gitconfig"))))
        .or_else(|| {
            xdg_config
                .as_ref()
                .and_then(|xdg| existing(xdg.join("git/config")))
        });
    push("GIT_CONFIG_GLOBAL", git_config);
    push("SSH_AUTH_SOCK", non_empty_env("SSH_AUTH_SOCK"));

    let userconfig = if request_sets(request_environment, "npm_config_userconfig") {
        None
    } else {
        npm_env("npm_config_userconfig", "NPM_CONFIG_USERCONFIG")
            .or_else(|| home.as_ref().and_then(|h| existing(h.join(".npmrc"))))
    };
    let npmrc_store_dir = userconfig
        .as_deref()
        .and_then(|p| rc_store_dir(Path::new(p), home.as_deref()));
    push("npm_config_userconfig", userconfig);

    let npm_cache = npm_env("npm_config_cache", "NPM_CONFIG_CACHE")
        .or_else(|| home.as_ref().and_then(|h| existing(h.join(".npm"))));
    push("npm_config_cache", npm_cache);

    // Only inject `npm_config_store_dir` when the caller/host explicitly set it
    // (or userconfig uses `~/` without a project `.npmrc` override); host
    // defaults and global `pnpm/rc` live in the Sandbox's global `pnpm/rc` so
    // project `.npmrc` keeps higher priority.
    let store_dir =
        npm_env("npm_config_store_dir", "NPM_CONFIG_STORE_DIR").or_else(|| match npmrc_store_dir {
            Some(RcStoreDir::Expanded(expanded))
                if !project_sets_store_dir(Path::new(&request.directory)) =>
            {
                Some(expanded)
            }
            _ => None,
        });
    push("npm_config_store_dir", store_dir);

    let cache_dir = npm_env("npm_config_cache_dir", "NPM_CONFIG_CACHE_DIR")
        .or_else(|| home.as_ref().and_then(|h| existing(pnpm_cache_dir(h))));
    push("npm_config_cache_dir", cache_dir);
    vars
}

/// Syncs `<sandbox>/tmp`'s global `pnpm/rc` with the host's pnpm global rc or
/// platform default `store-dir` when `request.environment` selects `sandbox_tmp`
/// as `HOME`.
fn sync_sandbox_pnpm_rc(sandbox_tmp: &Path, request_environment: &[String]) -> io::Result<()> {
    if !scratch_home_selected(sandbox_tmp, request_environment) || !sandbox_tmp.is_dir() {
        return Ok(());
    }
    let home = non_empty_env("HOME").map(PathBuf::from);
    let target = sandbox_pnpm_rc_path(sandbox_tmp);
    let Some(content) = sandbox_pnpm_rc_content(home.as_deref()) else {
        match fs::remove_file(&target) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    };
    if fs::read_to_string(&target).ok().as_deref() == Some(content.as_str()) {
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_file_name(format!(
        ".rc.tmp.{}.{}",
        std::process::id(),
        PNPM_RC_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, content)?;
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn scratch_home_selected(sandbox_tmp: &Path, request_environment: &[String]) -> bool {
    let mut home = None;
    for entry in request_environment {
        if let Some(("HOME", value)) = entry.split_once('=') {
            home = Some(Path::new(value));
        }
    }
    home.is_some_and(|path| path == sandbox_tmp)
}

/// Builds the global `pnpm/rc` text placed under the Sandbox's `tmp/` `HOME`,
/// matching pnpm's host lookup (`$XDG_CONFIG_HOME/pnpm/rc`, else the OS user
/// pnpm rc) and falling back to the host's platform pnpm store directory.
fn sandbox_pnpm_rc_content(home: Option<&Path>) -> Option<String> {
    if let Some(rc_path) = host_pnpm_rc_path(home) {
        if let Ok(text) = fs::read_to_string(&rc_path) {
            return Some(rewrite_rc_store_dir(
                &text,
                home,
                default_pnpm_store_dir(home),
            ));
        }
    }
    default_pnpm_store_dir(home).map(|dir| format!("store-dir={}\n", dir.to_string_lossy()))
}

fn rewrite_rc_store_dir(
    text: &str,
    home: Option<&Path>,
    fallback_store: Option<OsString>,
) -> String {
    let parsed = parse_rc_store_dir(text, home);
    let mut out = String::new();
    match parsed {
        Some(RcStoreDir::Literal(_)) => {
            out.push_str(text);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        Some(RcStoreDir::Expanded(expanded)) => {
            for line in text.lines() {
                if !is_store_dir_line(line) {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            out.push_str(&format!("store-dir={}\n", expanded.to_string_lossy()));
        }
        None => {
            out.push_str(text);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if let Some(dir) = fallback_store {
                out.push_str(&format!("store-dir={}\n", dir.to_string_lossy()));
            }
        }
    }
    out
}

/// Resolves pnpm's host global rc path with the same priority as pnpm itself:
/// `$XDG_CONFIG_HOME/pnpm/rc` when `XDG_CONFIG_HOME` is non-empty, otherwise
/// the OS default (`~/Library/Preferences/pnpm/rc` on macOS, `~/.config/pnpm/rc`
/// elsewhere).
fn host_pnpm_rc_path(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(xdg) = non_empty_env("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("pnpm/rc"));
    }
    let h = home?;
    #[cfg(target_os = "macos")]
    {
        Some(h.join("Library/Preferences/pnpm/rc"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(h.join(".config/pnpm/rc"))
    }
}

fn sandbox_pnpm_rc_path(sandbox_tmp: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        sandbox_tmp.join("Library/Preferences/pnpm/rc")
    }
    #[cfg(not(target_os = "macos"))]
    {
        sandbox_tmp.join(".config/pnpm/rc")
    }
}

fn default_pnpm_store_dir(home: Option<&Path>) -> Option<OsString> {
    let h = home.filter(|h| h.is_dir())?;
    #[cfg(target_os = "macos")]
    {
        Some(h.join("Library/pnpm/store").into_os_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let data = non_empty_env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| h.join(".local/share"));
        Some(data.join("pnpm/store").into_os_string())
    }
}

fn pnpm_cache_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library/Caches/pnpm")
    }
    #[cfg(not(target_os = "macos"))]
    {
        non_empty_env("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"))
            .join("pnpm")
    }
}

/// Checks whether the command's directory (or its `pnpm-workspace.yaml`
/// workspace root) sets `store-dir` in `.npmrc`.
fn project_sets_store_dir(dir: &Path) -> bool {
    if rc_store_dir(&dir.join(".npmrc"), None).is_some() {
        return true;
    }
    for ancestor in dir.ancestors().skip(1) {
        if ancestor.join("pnpm-workspace.yaml").is_file() {
            return rc_store_dir(&ancestor.join(".npmrc"), None).is_some();
        }
    }
    false
}

/// Reads `store-dir` from an npm/pnpm ini rc file, expanding a leading `~/`.
fn rc_store_dir(path: &Path, home: Option<&Path>) -> Option<RcStoreDir> {
    let text = fs::read_to_string(path).ok()?;
    parse_rc_store_dir(&text, home)
}

fn is_store_dir_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
        return false;
    }
    trimmed
        .split_once('=')
        .is_some_and(|(key, _)| matches!(key.trim(), "store-dir" | "store_dir"))
}

fn parse_rc_store_dir(text: &str, home: Option<&Path>) -> Option<RcStoreDir> {
    let mut found = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        if !matches!(key.trim(), "store-dir" | "store_dir") {
            continue;
        }
        let value = value.trim();
        let unquoted = if (value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\''))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        if !unquoted.is_empty() {
            let parsed = match (unquoted.strip_prefix("~/"), home) {
                (Some(rest), Some(h)) => RcStoreDir::Expanded(h.join(rest).into_os_string()),
                _ => RcStoreDir::Literal(OsString::from(unquoted)),
            };
            found = Some(parsed);
        }
    }
    found
}

fn request_sets(environment: &[String], name: &str) -> bool {
    let fold_case = name.starts_with("npm_config_");
    environment.iter().any(|entry| {
        entry.split_once('=').is_some_and(|(key, _)| {
            if fold_case {
                key.eq_ignore_ascii_case(name)
            } else {
                key == name
            }
        })
    })
}

fn npm_env(lower: &str, upper: &str) -> Option<OsString> {
    non_empty_env(lower).or_else(|| non_empty_env(upper))
}

fn non_empty_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommandIdentity;
    use std::sync::Mutex;

    static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

    fn dummy_request(dir: &Path, env: Vec<String>) -> ExecRequest {
        ExecRequest {
            identity: CommandIdentity { uid: 501, gid: 20 },
            arguments: vec!["/bin/sh".into()],
            environment: env,
            directory: dir.display().to_string(),
            stdin: None,
        }
    }

    #[test]
    fn rc_store_dir_distinguishes_literal_and_tilde_expanded_entries() {
        let home = Path::new("/Users/tester");
        assert_eq!(
            parse_rc_store_dir("# comment\nstore-dir = ~/my-store\n", Some(home)),
            Some(RcStoreDir::Expanded("/Users/tester/my-store".into()))
        );
        assert_eq!(
            parse_rc_store_dir("store-dir=\"/abs/store\"\n", Some(home)),
            Some(RcStoreDir::Literal("/abs/store".into()))
        );
        assert_eq!(
            parse_rc_store_dir("store-dir=relative-store\n", Some(home)),
            Some(RcStoreDir::Literal("relative-store".into()))
        );
        assert_eq!(
            parse_rc_store_dir("; store-dir=/ignored\n", Some(home)),
            None
        );
    }

    #[test]
    fn host_rc_and_store_env_precedence_rules() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved: Vec<(&str, Option<OsString>)> = [
            "HOME",
            "XDG_CONFIG_HOME",
            "npm_config_userconfig",
            "NPM_CONFIG_USERCONFIG",
            "npm_config_store_dir",
            "NPM_CONFIG_STORE_DIR",
        ]
        .into_iter()
        .map(|k| (k, std::env::var_os(k)))
        .collect();
        for (k, _) in &saved {
            std::env::remove_var(k);
        }

        let base = std::env::temp_dir().join(format!("layerfs-exec-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let xdg = base.join("xdg");
        let proj = base.join("proj");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(xdg.join("pnpm")).unwrap();
        fs::create_dir_all(&proj).unwrap();
        std::env::set_var("HOME", &home);

        // Without XDG_CONFIG_HOME, macOS selects Library/Preferences/pnpm/rc; with it, XDG wins.
        #[cfg(target_os = "macos")]
        assert_eq!(
            host_pnpm_rc_path(Some(&home)),
            Some(home.join("Library/Preferences/pnpm/rc"))
        );
        std::env::set_var("XDG_CONFIG_HOME", &xdg);
        assert_eq!(host_pnpm_rc_path(Some(&home)), Some(xdg.join("pnpm/rc")));
        fs::write(xdg.join("pnpm/rc"), "store-dir=/xdg/store\n").unwrap();
        assert_eq!(
            sandbox_pnpm_rc_content(Some(&home)),
            Some("store-dir=/xdg/store\n".into())
        );

        // Global XDG rc does not emit npm_config_store_dir env var; project .npmrc stays intact.
        let vars = user_environment(&dummy_request(&proj, Vec::new()));
        assert!(
            !vars.iter().any(|(k, _)| *k == "npm_config_store_dir"),
            "unexpected env store_dir override: {vars:?}"
        );

        // User .npmrc with ~/... sets npm_config_store_dir only when project has no .npmrc.
        fs::write(home.join(".npmrc"), "store-dir=~/tilde-store\n").unwrap();
        let vars = user_environment(&dummy_request(&proj, Vec::new()));
        assert!(vars.iter().any(|(k, v)| {
            *k == "npm_config_store_dir" && v == &home.join("tilde-store").into_os_string()
        }));

        fs::write(proj.join(".npmrc"), "store-dir=/proj/store\n").unwrap();
        let vars = user_environment(&dummy_request(&proj, Vec::new()));
        assert!(!vars.iter().any(|(k, _)| *k == "npm_config_store_dir"));

        // Explicit host env var overrides project .npmrc; request env suppresses injection.
        std::env::set_var("NPM_CONFIG_STORE_DIR", "/host/env/store");
        let vars = user_environment(&dummy_request(&proj, Vec::new()));
        assert!(vars
            .iter()
            .any(|(k, v)| *k == "npm_config_store_dir" && v == "/host/env/store"));
        let vars = user_environment(&dummy_request(
            &proj,
            vec!["Npm_Config_Store_Dir=/req/store".into()],
        ));
        assert!(!vars.iter().any(|(k, _)| *k == "npm_config_store_dir"));

        let _ = fs::remove_dir_all(&base);
        for (k, v) in saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}
