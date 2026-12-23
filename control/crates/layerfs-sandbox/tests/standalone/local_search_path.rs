//! A native (macOS) local Sandbox's daemon and commands start with this
//! process's own PATH, so this user's tools (`node` in `~/.local/bin`,
//! Homebrew's `/opt/homebrew/bin`) are found as in the caller's shell; with
//! no PATH, or an empty one, a container's search path and Homebrew's.
//! Commands also receive `RUSTUP_HOME`, `CARGO_HOME`, `GIT_CONFIG_GLOBAL`,
//! `SSH_AUTH_SOCK` and npm/pnpm config/cache locations from the caller's
//! environment or real `HOME` when present, while `HOME` stays the Sandbox's
//! scratch directory. A small shell script stands in for the daemon.
#![cfg(target_os = "macos")]
use layerfs_sandbox::{process::Sandbox, spawn::Local, CommandIdentity, ExecRequest, RuntimeError};
use std::{
    ffi::OsString,
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};

static ENV_LOCK: Mutex<()> = Mutex::new(());
static NEXT: AtomicUsize = AtomicUsize::new(0);
const WAIT: Duration = Duration::from_secs(10);
const FALLBACK: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/opt/homebrew/bin";

/// A fresh 0755 runtime root and a stand-in daemon that prints its
/// environment, then its listener line, then waits.
fn fixture() -> (PathBuf, PathBuf) {
    let base = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "layerfs-search-path-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("root")).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(base.join("root"), fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = base.join("daemon.sh");
    fs::write(
        &daemon,
        "#!/bin/sh\n[ \"$1\" = --config ] && [ -f \"$2\" ] || exit 3\n/usr/bin/env >&2\necho \"LAYERFS_DAEMON_LISTEN 127.0.0.1:40404\"\nexec /bin/sleep 60\n",
    )
    .unwrap();
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
    (base.join("root"), daemon)
}

fn started(root: &Path, daemon: &Path, name: &str) -> Sandbox {
    Local::process(root)
        .unwrap()
        .naming(name)
        .unwrap()
        .create(daemon, b"setup bytes", WAIT, Vec::new())
        .unwrap()
}

/// The daemon's PATH line, from its log.
fn daemon_path(sandbox: &Sandbox) -> String {
    let log = String::from_utf8(sandbox.log_tail(200, 16384).unwrap()).unwrap();
    log.lines()
        .find_map(|line| line.strip_prefix("PATH="))
        .unwrap_or_else(|| panic!("no PATH line: {log}"))
        .to_owned()
}

/// A command's PATH: `printf` by its absolute path, so a lookup is not needed.
fn command_path(sandbox: &Sandbox, environment: &[&str]) -> String {
    let request = ExecRequest {
        identity: CommandIdentity {
            uid: nix::unistd::Uid::effective().as_raw(),
            gid: nix::unistd::Gid::effective().as_raw(),
        },
        arguments: vec!["/bin/sh".into(), "-c".into(), "printf %s \"$PATH\"".into()],
        environment: environment.iter().map(|e| e.to_string()).collect(),
        directory: sandbox.directory().display().to_string(),
        stdin: None,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = sandbox.run(&request, &mut out, &mut err).unwrap();
    assert_eq!(exit.code, 0, "{}", String::from_utf8_lossy(&err));
    String::from_utf8(out).unwrap()
}

#[test]
fn a_native_daemon_and_its_commands_start_with_this_processs_path() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (root, daemon) = fixture();
    let own = "/Users/someone/.local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";
    let saved = std::env::var_os("PATH");
    std::env::set_var("PATH", own);
    let mut sandbox = started(&root, &daemon, "layerfs-path-1");
    assert_eq!(daemon_path(&sandbox), own);
    assert_eq!(command_path(&sandbox, &[]), own);
    // a command's own PATH still wins
    assert_eq!(
        command_path(&sandbox, &["PATH=/opt/x/bin:/bin"]),
        "/opt/x/bin:/bin"
    );
    // no PATH, then an empty one: a container's search path and Homebrew's
    std::env::remove_var("PATH");
    assert_eq!(command_path(&sandbox, &[]), FALLBACK);
    std::env::set_var("PATH", "");
    assert_eq!(command_path(&sandbox, &[]), FALLBACK);
    let mut second = started(&root, &daemon, "layerfs-path-2");
    assert_eq!(daemon_path(&second), FALLBACK);
    match saved {
        Some(path) => std::env::set_var("PATH", path),
        None => std::env::remove_var("PATH"),
    }
    for sandbox in [&mut sandbox, &mut second] {
        sandbox.stop(1).unwrap();
        sandbox.delete().unwrap();
    }
    let _ = fs::remove_dir_all(root.parent().unwrap());
}

/// A command's output for `script`, `printf` by its absolute path, so a
/// lookup is not needed.
fn command_script(sandbox: &Sandbox, script: &str, environment: &[&str]) -> String {
    command_script_in(sandbox, sandbox.directory(), script, environment)
}

fn command_script_in(
    sandbox: &Sandbox,
    directory: &Path,
    script: &str,
    environment: &[&str],
) -> String {
    let request = ExecRequest {
        identity: CommandIdentity {
            uid: nix::unistd::Uid::effective().as_raw(),
            gid: nix::unistd::Gid::effective().as_raw(),
        },
        arguments: vec!["/bin/sh".into(), "-c".into(), script.into()],
        environment: environment.iter().map(|e| e.to_string()).collect(),
        directory: directory.display().to_string(),
        stdin: None,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = sandbox.run(&request, &mut out, &mut err).unwrap();
    assert_eq!(exit.code, 0, "{}", String::from_utf8_lossy(&err));
    String::from_utf8(out).unwrap()
}

struct SavedEnv(Vec<(&'static str, Option<OsString>)>);

impl SavedEnv {
    fn capture(names: &[&'static str]) -> Self {
        Self(
            names
                .iter()
                .map(|&name| (name, std::env::var_os(name)))
                .collect(),
        )
    }
}

impl Drop for SavedEnv {
    fn drop(&mut self) {
        for (name, value) in &self.0 {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}

#[test]
fn a_native_command_receives_existing_user_toolchain_and_git_locations() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _saved = SavedEnv::capture(&[
        "HOME",
        "RUSTUP_HOME",
        "CARGO_HOME",
        "GIT_CONFIG_GLOBAL",
        "XDG_CONFIG_HOME",
        "SSH_AUTH_SOCK",
        "npm_config_userconfig",
        "NPM_CONFIG_USERCONFIG",
        "npm_config_cache",
        "NPM_CONFIG_CACHE",
        "npm_config_store_dir",
        "NPM_CONFIG_STORE_DIR",
        "npm_config_cache_dir",
        "NPM_CONFIG_CACHE_DIR",
    ]);
    let (root, daemon) = fixture();
    let base = root.parent().unwrap();
    let user_home = base.join("user-home");
    fs::create_dir_all(&user_home).unwrap();
    for name in [
        "RUSTUP_HOME",
        "CARGO_HOME",
        "GIT_CONFIG_GLOBAL",
        "XDG_CONFIG_HOME",
        "SSH_AUTH_SOCK",
        "npm_config_userconfig",
        "NPM_CONFIG_USERCONFIG",
        "npm_config_cache",
        "NPM_CONFIG_CACHE",
        "npm_config_store_dir",
        "NPM_CONFIG_STORE_DIR",
        "npm_config_cache_dir",
        "NPM_CONFIG_CACHE_DIR",
    ] {
        std::env::remove_var(name);
    }
    std::env::set_var("HOME", &user_home);

    let mut sandbox = started(&root, &daemon, "layerfs-user-env-1");
    let scratch_home = format!("HOME={}", sandbox.tmp().display());
    let probe =
        "printf '%s|%s|%s|%s' \"$HOME\" \"${RUSTUP_HOME:-unset}\" \"${CARGO_HOME:-unset}\" \"${GIT_CONFIG_GLOBAL:-unset}\"";

    // absent under HOME: none of the three is set, and HOME stays the Sandbox's tmp
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!("{}|unset|unset|unset", sandbox.tmp().display())
    );

    // XDG git config under ~/.config/git/config when ~/.gitconfig is absent
    let xdg_default = user_home.join(".config/git/config");
    fs::create_dir_all(xdg_default.parent().unwrap()).unwrap();
    fs::write(&xdg_default, "[user]\n\tname = XdgUser\n").unwrap();
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|unset|unset|{}",
            sandbox.tmp().display(),
            xdg_default.display()
        )
    );

    // XDG_CONFIG_HOME/git/config when XDG_CONFIG_HOME is set
    let custom_xdg = base.join("xdg-config");
    let custom_xdg_git = custom_xdg.join("git/config");
    fs::create_dir_all(custom_xdg_git.parent().unwrap()).unwrap();
    fs::write(&custom_xdg_git, "[user]\n\tname = CustomXdg\n").unwrap();
    std::env::set_var("XDG_CONFIG_HOME", &custom_xdg);
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|unset|unset|{}",
            sandbox.tmp().display(),
            custom_xdg_git.display()
        )
    );

    // ~/.rustup, ~/.cargo and ~/.gitconfig present: all three passed through,
    // with ~/.gitconfig chosen ahead of XDG, while HOME remains the Sandbox's tmp
    let rustup = user_home.join(".rustup");
    let cargo = user_home.join(".cargo");
    let gitconfig = user_home.join(".gitconfig");
    fs::create_dir(&rustup).unwrap();
    fs::create_dir(&cargo).unwrap();
    fs::write(&gitconfig, "[user]\n\tname = HomeUser\n").unwrap();
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|{}|{}|{}",
            sandbox.tmp().display(),
            rustup.display(),
            cargo.display(),
            gitconfig.display()
        )
    );

    // caller environment variables take precedence over HOME defaults
    std::env::set_var("RUSTUP_HOME", "/custom/env/rustup");
    std::env::set_var("CARGO_HOME", "/custom/env/cargo");
    std::env::set_var("GIT_CONFIG_GLOBAL", "/custom/env/gitconfig");
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|/custom/env/rustup|/custom/env/cargo|/custom/env/gitconfig",
            sandbox.tmp().display()
        )
    );

    // explicit request environment entries take precedence over both
    assert_eq!(
        command_script(
            &sandbox,
            probe,
            &[
                &scratch_home,
                "RUSTUP_HOME=/req/rustup",
                "CARGO_HOME=/req/cargo",
                "GIT_CONFIG_GLOBAL=/req/gitconfig",
            ]
        ),
        format!(
            "{}|/req/rustup|/req/cargo|/req/gitconfig",
            sandbox.tmp().display()
        )
    );

    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn a_native_command_receives_npm_pnpm_and_ssh_agent_locations() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env_names = [
        "HOME",
        "XDG_CONFIG_HOME",
        "SSH_AUTH_SOCK",
        "npm_config_userconfig",
        "NPM_CONFIG_USERCONFIG",
        "npm_config_cache",
        "NPM_CONFIG_CACHE",
        "npm_config_store_dir",
        "NPM_CONFIG_STORE_DIR",
        "npm_config_cache_dir",
        "NPM_CONFIG_CACHE_DIR",
    ];
    let _saved = SavedEnv::capture(&env_names);
    for name in &env_names[1..] {
        std::env::remove_var(name);
    }

    let (root, daemon) = fixture();
    let base = root.parent().unwrap();
    let user_home = base.join("user-home");
    fs::create_dir_all(&user_home).unwrap();
    std::env::set_var("HOME", &user_home);

    let mut sandbox = started(&root, &daemon, "layerfs-node-env-1");
    let scratch_home = format!("HOME={}", sandbox.tmp().display());
    let probe = "printf '%s|%s|%s|%s|%s|%s' \"$HOME\" \"${npm_config_userconfig:-unset}\" \"${npm_config_cache:-unset}\" \"${npm_config_store_dir:-unset}\" \"${npm_config_cache_dir:-unset}\" \"${SSH_AUTH_SOCK:-unset}\"";

    // absent under HOME: npm_config_store_dir env var stays unset (so project
    // .npmrc is never overridden) while the Sandbox's global pnpm/rc carries
    // ~/Library/pnpm/store; HOME stays scratch tmp
    let default_store = user_home.join("Library/pnpm/store");
    let sandbox_pnpm_rc = sandbox.tmp().join("Library/Preferences/pnpm/rc");
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!("{}|unset|unset|unset|unset|unset", sandbox.tmp().display())
    );
    assert_eq!(
        fs::read_to_string(&sandbox_pnpm_rc).unwrap(),
        format!("store-dir={}\n", default_store.display())
    );

    // ~/.npmrc, ~/.npm, ~/Library/pnpm/store, ~/Library/Caches/pnpm and SSH_AUTH_SOCK present
    let npmrc = user_home.join(".npmrc");
    let npm_cache = user_home.join(".npm");
    let pnpm_cache = user_home.join("Library/Caches/pnpm");
    fs::write(&npmrc, "registry=https://registry.example/\n").unwrap();
    fs::create_dir_all(&npm_cache).unwrap();
    fs::create_dir_all(&default_store).unwrap();
    fs::create_dir_all(&pnpm_cache).unwrap();
    std::env::set_var("SSH_AUTH_SOCK", "/tmp/host-ssh-agent.sock");
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|{}|{}|unset|{}|/tmp/host-ssh-agent.sock",
            sandbox.tmp().display(),
            npmrc.display(),
            npm_cache.display(),
            pnpm_cache.display(),
        )
    );
    assert_eq!(
        fs::read_to_string(&sandbox_pnpm_rc).unwrap(),
        format!("store-dir={}\n", default_store.display())
    );

    // ~/Library/Preferences/pnpm/rc store-dir is written to Sandbox pnpm/rc (not env)
    let pnpm_rc = user_home.join("Library/Preferences/pnpm/rc");
    fs::create_dir_all(pnpm_rc.parent().unwrap()).unwrap();
    fs::write(&pnpm_rc, "store-dir=~/custom-pnpm-store\n").unwrap();
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|{}|{}|unset|{}|/tmp/host-ssh-agent.sock",
            sandbox.tmp().display(),
            npmrc.display(),
            npm_cache.display(),
            pnpm_cache.display(),
        )
    );
    assert_eq!(
        fs::read_to_string(&sandbox_pnpm_rc).unwrap(),
        format!(
            "store-dir={}\n",
            user_home.join("custom-pnpm-store").display()
        )
    );

    // XDG_CONFIG_HOME/pnpm/rc takes precedence over ~/Library/Preferences/pnpm/rc
    let xdg_dir = base.join("xdg-config");
    let xdg_rc = xdg_dir.join("pnpm/rc");
    fs::create_dir_all(xdg_rc.parent().unwrap()).unwrap();
    fs::write(&xdg_rc, "store-dir=/from/xdg/store\n").unwrap();
    std::env::set_var("XDG_CONFIG_HOME", &xdg_dir);
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|{}|{}|unset|{}|/tmp/host-ssh-agent.sock",
            sandbox.tmp().display(),
            npmrc.display(),
            npm_cache.display(),
            pnpm_cache.display(),
        )
    );
    assert_eq!(
        fs::read_to_string(&sandbox_pnpm_rc).unwrap(),
        "store-dir=/from/xdg/store\n"
    );
    std::env::remove_var("XDG_CONFIG_HOME");

    // ~/.npmrc with explicit store-dir leaves npm_config_store_dir unset so .npmrc wins
    fs::write(&npmrc, "store-dir=/from/npmrc/store\n").unwrap();
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|{}|{}|unset|{}|/tmp/host-ssh-agent.sock",
            sandbox.tmp().display(),
            npmrc.display(),
            npm_cache.display(),
            pnpm_cache.display(),
        )
    );

    // caller environment variables override HOME defaults (including uppercase NPM_CONFIG_*)
    std::env::set_var("NPM_CONFIG_USERCONFIG", "/env/npmrc");
    std::env::set_var("npm_config_cache", "/env/npm-cache");
    std::env::set_var("NPM_CONFIG_STORE_DIR", "/env/pnpm-store");
    std::env::set_var("npm_config_cache_dir", "/env/pnpm-cache");
    std::env::set_var("SSH_AUTH_SOCK", "/env/ssh.sock");
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|/env/npmrc|/env/npm-cache|/env/pnpm-store|/env/pnpm-cache|/env/ssh.sock",
            sandbox.tmp().display()
        )
    );

    // explicit request environment entries override both (including uppercase NPM_CONFIG_*)
    let upper_probe = "printf '%s|%s|%s|%s|%s|%s' \"${npm_config_userconfig:-unset}\" \"${NPM_CONFIG_CACHE:-unset}\" \"${npm_config_cache:-unset}\" \"${NPM_CONFIG_STORE_DIR:-unset}\" \"${npm_config_store_dir:-unset}\" \"${SSH_AUTH_SOCK:-unset}\"";
    assert_eq!(
        command_script(
            &sandbox,
            upper_probe,
            &[
                &scratch_home,
                "npm_config_userconfig=/req/npmrc",
                "NPM_CONFIG_CACHE=/req/npm-cache",
                "NPM_CONFIG_STORE_DIR=/req/pnpm-store",
                "SSH_AUTH_SOCK=/req/ssh.sock",
            ]
        ),
        "/req/npmrc|/req/npm-cache|unset|/req/pnpm-store|unset|/req/ssh.sock"
    );

    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    let _ = fs::remove_dir_all(base);
}

fn find_pnpm() -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("pnpm");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(home).join(".local/bin/pnpm");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Table-driven regression guard running real `pnpm` inside `Sandbox::run`
/// to verify store-dir precedence across host defaults, `~/.npmrc` (`~/` /
/// absolute / relative), XDG & macOS `pnpm/rc`, project `.npmrc` (and pnpm
/// workspace root `.npmrc`), and explicit caller/host env overrides.
#[test]
fn a_native_command_respects_pnpm_store_dir_precedence() {
    let Some(pnpm) = find_pnpm() else {
        eprintln!("NOT_RUN: pnpm binary not found");
        return;
    };
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env_names = [
        "HOME",
        "XDG_CONFIG_HOME",
        "npm_config_userconfig",
        "NPM_CONFIG_USERCONFIG",
        "npm_config_store_dir",
        "NPM_CONFIG_STORE_DIR",
    ];
    let _saved = SavedEnv::capture(&env_names);

    let (root, daemon) = fixture();
    let base = root.parent().unwrap();
    let mut sandbox = started(&root, &daemon, "layerfs-pnpm-prec-1");
    let scratch_home = format!("HOME={}", sandbox.tmp().display());
    let project_store = base.join("project-store");
    let host_abs_store = base.join("host-abs-store");
    let xdg_store = base.join("xdg-store");
    let mac_rc_store = base.join("mac-rc-store");
    let host_env_store = base.join("host-env-store");
    let req_store = base.join("req-store");

    enum HostRc {
        None,
        UserNpmrc(String),
        XdgRc(String),
        MacRc(String),
        BothRc { xdg: String, mac: String },
    }
    enum ProjectCfg {
        None,
        RootNpmrc,
        WorkspaceSubdir,
    }
    enum Expected {
        HostDefault,
        HomeSubdir(&'static str),
        Abs(PathBuf),
        ProjectRelative(&'static str),
        ProjectStore,
    }
    struct Case<'a> {
        name: &'a str,
        host_rc: HostRc,
        host_env_store: Option<PathBuf>,
        project: ProjectCfg,
        request_env: Vec<String>,
        expected: Expected,
    }

    let host_abs_rc = format!("store-dir={}\n", host_abs_store.display());
    let xdg_rc = format!("store-dir={}\n", xdg_store.display());
    let mac_rc = format!("store-dir={}\n", mac_rc_store.display());

    let cases = [
        Case {
            name: "default_no_project",
            host_rc: HostRc::None,
            host_env_store: None,
            project: ProjectCfg::None,
            request_env: vec![],
            expected: Expected::HostDefault,
        },
        Case {
            name: "default_with_project",
            host_rc: HostRc::None,
            host_env_store: None,
            project: ProjectCfg::RootNpmrc,
            request_env: vec![],
            expected: Expected::ProjectStore,
        },
        Case {
            name: "user_tilde_no_project",
            host_rc: HostRc::UserNpmrc("store-dir=~/host-tilde-store\n".into()),
            host_env_store: None,
            project: ProjectCfg::None,
            request_env: vec![],
            expected: Expected::HomeSubdir("host-tilde-store"),
        },
        Case {
            name: "user_tilde_with_project",
            host_rc: HostRc::UserNpmrc("store-dir=~/host-tilde-store\n".into()),
            host_env_store: None,
            project: ProjectCfg::RootNpmrc,
            request_env: vec![],
            expected: Expected::ProjectStore,
        },
        Case {
            name: "user_abs_no_project",
            host_rc: HostRc::UserNpmrc(host_abs_rc.clone()),
            host_env_store: None,
            project: ProjectCfg::None,
            request_env: vec![],
            expected: Expected::Abs(host_abs_store.clone()),
        },
        Case {
            name: "user_abs_with_project",
            host_rc: HostRc::UserNpmrc(host_abs_rc.clone()),
            host_env_store: None,
            project: ProjectCfg::RootNpmrc,
            request_env: vec![],
            expected: Expected::ProjectStore,
        },
        Case {
            name: "user_relative_no_project",
            host_rc: HostRc::UserNpmrc("store-dir=relative-store\n".into()),
            host_env_store: None,
            project: ProjectCfg::None,
            request_env: vec![],
            expected: Expected::ProjectRelative("relative-store"),
        },
        Case {
            name: "user_relative_with_project",
            host_rc: HostRc::UserNpmrc("store-dir=relative-store\n".into()),
            host_env_store: None,
            project: ProjectCfg::RootNpmrc,
            request_env: vec![],
            expected: Expected::ProjectStore,
        },
        Case {
            name: "xdg_no_project",
            host_rc: HostRc::XdgRc(xdg_rc.clone()),
            host_env_store: None,
            project: ProjectCfg::None,
            request_env: vec![],
            expected: Expected::Abs(xdg_store.clone()),
        },
        Case {
            name: "xdg_with_project",
            host_rc: HostRc::XdgRc(xdg_rc.clone()),
            host_env_store: None,
            project: ProjectCfg::RootNpmrc,
            request_env: vec![],
            expected: Expected::ProjectStore,
        },
        Case {
            name: "mac_rc_no_project",
            host_rc: HostRc::MacRc(mac_rc.clone()),
            host_env_store: None,
            project: ProjectCfg::None,
            request_env: vec![],
            expected: Expected::Abs(mac_rc_store.clone()),
        },
        Case {
            name: "mac_rc_with_project",
            host_rc: HostRc::MacRc(mac_rc.clone()),
            host_env_store: None,
            project: ProjectCfg::RootNpmrc,
            request_env: vec![],
            expected: Expected::ProjectStore,
        },
        Case {
            name: "both_rc_xdg_wins_no_project",
            host_rc: HostRc::BothRc {
                xdg: xdg_rc.clone(),
                mac: mac_rc.clone(),
            },
            host_env_store: None,
            project: ProjectCfg::None,
            request_env: vec![],
            expected: Expected::Abs(xdg_store.clone()),
        },
        Case {
            name: "both_rc_with_project",
            host_rc: HostRc::BothRc {
                xdg: xdg_rc,
                mac: mac_rc,
            },
            host_env_store: None,
            project: ProjectCfg::RootNpmrc,
            request_env: vec![],
            expected: Expected::ProjectStore,
        },
        Case {
            name: "workspace_subdir_with_project",
            host_rc: HostRc::None,
            host_env_store: None,
            project: ProjectCfg::WorkspaceSubdir,
            request_env: vec![],
            expected: Expected::ProjectStore,
        },
        Case {
            name: "host_env_overrides_project",
            host_rc: HostRc::None,
            host_env_store: Some(host_env_store.clone()),
            project: ProjectCfg::RootNpmrc,
            request_env: vec![],
            expected: Expected::Abs(host_env_store.clone()),
        },
        Case {
            name: "request_env_overrides_host_and_project",
            host_rc: HostRc::None,
            host_env_store: Some(host_env_store.clone()),
            project: ProjectCfg::RootNpmrc,
            request_env: vec![format!("Npm_Config_Store_Dir={}", req_store.display())],
            expected: Expected::Abs(req_store.clone()),
        },
        Case {
            name: "request_userconfig_without_store_falls_back_to_host_default",
            host_rc: HostRc::UserNpmrc(host_abs_rc),
            host_env_store: None,
            project: ProjectCfg::None,
            request_env: vec![format!(
                "NPM_CONFIG_USERCONFIG={}",
                base.join("req-only-registry.npmrc").display()
            )],
            expected: Expected::HostDefault,
        },
    ];

    fs::write(
        base.join("req-only-registry.npmrc"),
        "registry=https://registry.example/\n",
    )
    .unwrap();

    for (idx, case) in cases.iter().enumerate() {
        for name in &env_names {
            std::env::remove_var(name);
        }
        let case_dir = base.join(format!("case-{idx}-{}", case.name));
        let user_home = case_dir.join("home");
        let xdg_dir = case_dir.join("xdg");
        let proj_dir = case_dir.join("project");
        fs::create_dir_all(&user_home).unwrap();
        fs::create_dir_all(&proj_dir).unwrap();
        std::env::set_var("HOME", &user_home);

        match &case.host_rc {
            HostRc::None => {}
            HostRc::UserNpmrc(body) => {
                fs::write(user_home.join(".npmrc"), body).unwrap();
            }
            HostRc::XdgRc(body) => {
                let rc = xdg_dir.join("pnpm/rc");
                fs::create_dir_all(rc.parent().unwrap()).unwrap();
                fs::write(&rc, body).unwrap();
                std::env::set_var("XDG_CONFIG_HOME", &xdg_dir);
            }
            HostRc::MacRc(body) => {
                let rc = user_home.join("Library/Preferences/pnpm/rc");
                fs::create_dir_all(rc.parent().unwrap()).unwrap();
                fs::write(&rc, body).unwrap();
            }
            HostRc::BothRc { xdg, mac } => {
                let xdg_rc = xdg_dir.join("pnpm/rc");
                fs::create_dir_all(xdg_rc.parent().unwrap()).unwrap();
                fs::write(&xdg_rc, xdg).unwrap();
                std::env::set_var("XDG_CONFIG_HOME", &xdg_dir);
                let mac_rc = user_home.join("Library/Preferences/pnpm/rc");
                fs::create_dir_all(mac_rc.parent().unwrap()).unwrap();
                fs::write(&mac_rc, mac).unwrap();
            }
        }
        if let Some(dir) = &case.host_env_store {
            std::env::set_var("npm_config_store_dir", dir);
        }

        let cwd = match case.project {
            ProjectCfg::None => proj_dir.clone(),
            ProjectCfg::RootNpmrc => {
                fs::write(
                    proj_dir.join(".npmrc"),
                    format!("store-dir={}\n", project_store.display()),
                )
                .unwrap();
                proj_dir.clone()
            }
            ProjectCfg::WorkspaceSubdir => {
                fs::write(
                    proj_dir.join("pnpm-workspace.yaml"),
                    "packages:\n  - 'packages/*'\n",
                )
                .unwrap();
                fs::write(
                    proj_dir.join(".npmrc"),
                    format!("store-dir={}\n", project_store.display()),
                )
                .unwrap();
                let sub = proj_dir.join("packages/web");
                fs::create_dir_all(&sub).unwrap();
                sub
            }
        };

        let mut env_refs = vec![scratch_home.as_str()];
        for entry in &case.request_env {
            env_refs.push(entry.as_str());
        }
        let script = format!("\"{}\" store path", pnpm.display());
        let actual = command_script_in(&sandbox, &cwd, &script, &env_refs)
            .trim()
            .to_owned();
        let expected_base = match &case.expected {
            Expected::HostDefault => user_home.join("Library/pnpm/store"),
            Expected::HomeSubdir(sub) => user_home.join(sub),
            Expected::Abs(path) => path.clone(),
            Expected::ProjectRelative(rel) => cwd.join(rel),
            Expected::ProjectStore => project_store.clone(),
        };
        assert!(
            actual.starts_with(&format!("{}/", expected_base.display())),
            "case `{}`: expected store under {}, got `{actual}`",
            case.name,
            expected_base.display()
        );
    }

    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn a_native_command_parses_rc_store_dir_and_respects_project_npmrc_without_pnpm() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env_names = [
        "HOME",
        "XDG_CONFIG_HOME",
        "npm_config_userconfig",
        "NPM_CONFIG_USERCONFIG",
        "npm_config_store_dir",
        "NPM_CONFIG_STORE_DIR",
    ];
    let _saved = SavedEnv::capture(&env_names);
    for name in &env_names[1..] {
        std::env::remove_var(name);
    }

    let (root, daemon) = fixture();
    let base = root.parent().unwrap().to_owned();
    let user_home = base.join("home");
    let xdg = base.join("xdg");
    let proj = base.join("proj");
    fs::create_dir_all(&user_home).unwrap();
    fs::create_dir_all(xdg.join("pnpm")).unwrap();
    fs::create_dir_all(&proj).unwrap();
    std::env::set_var("HOME", &user_home);
    std::env::set_var("XDG_CONFIG_HOME", &xdg);

    let mut sandbox = started(&root, &daemon, "layerfs-rc-parse-1");
    let scratch_home = format!("HOME={}", sandbox.tmp().display());
    let sandbox_pnpm_rc = sandbox.tmp().join("Library/Preferences/pnpm/rc");
    let default_store = user_home.join("Library/pnpm/store");
    let probe =
        "printf '%s|%s' \"${npm_config_store_dir:-unset}\" \"${NPM_CONFIG_STORE_DIR:-unset}\"";

    // `;` comment is ignored -> fallback store-dir appended to sandbox pnpm/rc
    fs::write(xdg.join("pnpm/rc"), "; store-dir=/ignored\n").unwrap();
    assert_eq!(
        command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
        "unset|unset"
    );
    assert_eq!(
        fs::read_to_string(&sandbox_pnpm_rc).unwrap(),
        format!(
            "; store-dir=/ignored\nstore-dir={}\n",
            default_store.display()
        )
    );

    // Quoted absolute and unquoted relative store-dir are kept literal (no fallback appended, no env var)
    for rc_text in ["store-dir=\"/abs/store\"\n", "store-dir=relative-store\n"] {
        fs::write(xdg.join("pnpm/rc"), rc_text).unwrap();
        assert_eq!(
            command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
            "unset|unset"
        );
        assert_eq!(fs::read_to_string(&sandbox_pnpm_rc).unwrap(), rc_text);
    }

    // `# comment` + `~/...` in pnpm/rc expands against HOME without setting npm_config_store_dir env
    fs::write(xdg.join("pnpm/rc"), "# comment\nstore-dir = ~/my-store\n").unwrap();
    assert_eq!(
        command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
        "unset|unset"
    );
    assert_eq!(
        fs::read_to_string(&sandbox_pnpm_rc).unwrap(),
        format!(
            "# comment\nstore-dir={}\n",
            user_home.join("my-store").display()
        )
    );

    // User .npmrc with ~/... injects npm_config_store_dir only when project has no .npmrc
    fs::write(user_home.join(".npmrc"), "store-dir=~/tilde-store\n").unwrap();
    assert_eq!(
        command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
        format!("{}|unset", user_home.join("tilde-store").display())
    );

    fs::write(proj.join(".npmrc"), "store-dir=/proj/store\n").unwrap();
    assert_eq!(
        command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
        "unset|unset"
    );

    // Explicit host env var overrides project .npmrc; request env suppresses injection
    std::env::set_var("NPM_CONFIG_STORE_DIR", "/host/env/store");
    assert_eq!(
        command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
        "/host/env/store|unset"
    );
    let upper_probe =
        "printf '%s|%s' \"${Npm_Config_Store_Dir:-unset}\" \"${npm_config_store_dir:-unset}\"";
    assert_eq!(
        command_script_in(
            &sandbox,
            &proj,
            upper_probe,
            &[&scratch_home, "Npm_Config_Store_Dir=/req/store"]
        ),
        "/req/store|unset"
    );

    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    let _ = fs::remove_dir_all(base);
}

fn assert_host_pnpm_rc_error(
    name: &str,
    expected_kind: io::ErrorKind,
    prepare: impl FnOnce(&Path, &Path) -> Option<PathBuf>,
) {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _saved = SavedEnv::capture(&["HOME", "XDG_CONFIG_HOME"]);
    std::env::remove_var("XDG_CONFIG_HOME");

    let (root, daemon) = fixture();
    let base = root.parent().unwrap().to_owned();
    let user_home = base.join("home");
    fs::create_dir_all(&user_home).unwrap();
    std::env::set_var("HOME", &user_home);
    let restore_chmod = prepare(&base, &user_home);

    let mut sandbox = started(&root, &daemon, name);
    let scratch_home = format!("HOME={}", sandbox.tmp().display());
    let sandbox_pnpm_rc = sandbox.tmp().join("Library/Preferences/pnpm/rc");
    let request = ExecRequest {
        identity: CommandIdentity {
            uid: nix::unistd::Uid::effective().as_raw(),
            gid: nix::unistd::Gid::effective().as_raw(),
        },
        arguments: vec!["/bin/sh".into(), "-c".into(), "true".into()],
        environment: vec![scratch_home],
        directory: sandbox.directory().display().to_string(),
        stdin: None,
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let failure = sandbox.run(&request, &mut out, &mut err).unwrap_err();
    assert!(!failure.attempted);
    assert!(
        matches!(&failure.cause, RuntimeError::Io(e) if e.kind() == expected_kind),
        "expected {expected_kind:?}, got {:?}",
        failure.cause
    );
    assert!(
        !sandbox_pnpm_rc.exists(),
        "must not silently write default store when host rc read fails"
    );

    if let Some(rc_file) = restore_chmod {
        fs::set_permissions(&rc_file, fs::Permissions::from_mode(0o644)).unwrap();
    }
    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn a_native_command_reports_unreadable_host_pnpm_rc_without_writing_default_store() {
    assert_host_pnpm_rc_error(
        "layerfs-rc-perm-1",
        io::ErrorKind::PermissionDenied,
        |_, home| {
            let rc_file = home.join("Library/Preferences/pnpm/rc");
            fs::create_dir_all(rc_file.parent().unwrap()).unwrap();
            fs::write(&rc_file, "store-dir=/from/host/store\n").unwrap();
            fs::set_permissions(&rc_file, fs::Permissions::from_mode(0o000)).unwrap();
            Some(rc_file)
        },
    );
}

#[test]
fn a_native_command_handles_single_quote_store_dir_without_panicking() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let env_names = [
        "HOME",
        "XDG_CONFIG_HOME",
        "npm_config_userconfig",
        "NPM_CONFIG_USERCONFIG",
        "npm_config_store_dir",
        "NPM_CONFIG_STORE_DIR",
    ];
    let _saved = SavedEnv::capture(&env_names);
    for name in &env_names[1..] {
        std::env::remove_var(name);
    }

    let (root, daemon) = fixture();
    let base = root.parent().unwrap().to_owned();
    let user_home = base.join("home");
    let xdg = base.join("xdg");
    let proj = base.join("proj");
    fs::create_dir_all(&user_home).unwrap();
    fs::create_dir_all(xdg.join("pnpm")).unwrap();
    fs::create_dir_all(&proj).unwrap();
    std::env::set_var("HOME", &user_home);
    std::env::set_var("XDG_CONFIG_HOME", &xdg);

    let mut sandbox = started(&root, &daemon, "layerfs-rc-single-quote-1");
    let scratch_home = format!("HOME={}", sandbox.tmp().display());
    let sandbox_pnpm_rc = sandbox.tmp().join("Library/Preferences/pnpm/rc");
    let probe =
        "printf '%s|%s' \"${npm_config_store_dir:-unset}\" \"${NPM_CONFIG_STORE_DIR:-unset}\"";

    // A lone `"` or `'` in host pnpm/rc must not panic on slicing and is preserved literally.
    for rc_text in ["store-dir=\"\n", "store-dir='\n"] {
        fs::write(xdg.join("pnpm/rc"), rc_text).unwrap();
        assert_eq!(
            command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
            "unset|unset"
        );
        assert_eq!(fs::read_to_string(&sandbox_pnpm_rc).unwrap(), rc_text);
    }

    // A lone `"` or `'` in project .npmrc must not panic and suppresses host ~/.npmrc expansion.
    fs::write(user_home.join(".npmrc"), "store-dir=~/tilde-store\n").unwrap();
    for rc_text in ["store-dir=\"\n", "store-dir='\n"] {
        fs::write(proj.join(".npmrc"), rc_text).unwrap();
        assert_eq!(
            command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
            "unset|unset"
        );
    }

    // Paired empty quotes remain ignored so host pnpm/rc receives the default store-dir.
    fs::remove_file(proj.join(".npmrc")).unwrap();
    fs::remove_file(user_home.join(".npmrc")).unwrap();
    let default_store = user_home.join("Library/pnpm/store");
    for rc_text in ["store-dir=\"\"\n", "store-dir=''\n"] {
        fs::write(xdg.join("pnpm/rc"), rc_text).unwrap();
        assert_eq!(
            command_script_in(&sandbox, &proj, probe, &[&scratch_home]),
            "unset|unset"
        );
        assert_eq!(
            fs::read_to_string(&sandbox_pnpm_rc).unwrap(),
            format!("{rc_text}store-dir={}\n", default_store.display())
        );
    }

    sandbox.stop(1).unwrap();
    sandbox.delete().unwrap();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn a_native_command_reports_non_utf8_host_pnpm_rc_without_writing_default_store() {
    assert_host_pnpm_rc_error(
        "layerfs-rc-utf8-1",
        io::ErrorKind::InvalidData,
        |base, _| {
            let xdg = base.join("xdg");
            let rc_file = xdg.join("pnpm/rc");
            fs::create_dir_all(rc_file.parent().unwrap()).unwrap();
            fs::write(&rc_file, [0xff, 0xfe, 0x00, b'\n']).unwrap();
            std::env::set_var("XDG_CONFIG_HOME", &xdg);
            None
        },
    );
}
