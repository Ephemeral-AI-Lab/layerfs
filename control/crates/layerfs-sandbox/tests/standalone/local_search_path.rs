//! A native (macOS) local Sandbox's daemon and commands start with this
//! process's own PATH, so this user's tools (`node` in `~/.local/bin`,
//! Homebrew's `/opt/homebrew/bin`) are found as in the caller's shell; with
//! no PATH, or an empty one, a container's search path and Homebrew's.
//! Commands also receive `RUSTUP_HOME`, `CARGO_HOME`, `GIT_CONFIG_GLOBAL`,
//! `SSH_AUTH_SOCK` and npm/pnpm config/cache locations from the caller's
//! environment or real `HOME` when present, while `HOME` stays the Sandbox's
//! scratch directory. A small shell script stands in for the daemon.
#![cfg(target_os = "macos")]
use layerfs_sandbox::{process::Sandbox, spawn::Local, CommandIdentity, ExecRequest};
use std::{
    ffi::OsString,
    fs,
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
    let request = ExecRequest {
        identity: CommandIdentity {
            uid: nix::unistd::Uid::effective().as_raw(),
            gid: nix::unistd::Gid::effective().as_raw(),
        },
        arguments: vec!["/bin/sh".into(), "-c".into(), script.into()],
        environment: environment.iter().map(|e| e.to_string()).collect(),
        directory: sandbox.directory().display().to_string(),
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

    // absent under HOME: only npm_config_store_dir defaults to ~/Library/pnpm/store
    // so pnpm never falls back to <workspace>/.pnpm-store; HOME stays scratch tmp
    let default_store = user_home.join("Library/pnpm/store");
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|unset|unset|{}|unset|unset",
            sandbox.tmp().display(),
            default_store.display()
        )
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
            "{}|{}|{}|{}|{}|/tmp/host-ssh-agent.sock",
            sandbox.tmp().display(),
            npmrc.display(),
            npm_cache.display(),
            default_store.display(),
            pnpm_cache.display(),
        )
    );

    // ~/Library/Preferences/pnpm/rc store-dir is forwarded when ~/.npmrc has none
    let pnpm_rc = user_home.join("Library/Preferences/pnpm/rc");
    fs::create_dir_all(pnpm_rc.parent().unwrap()).unwrap();
    fs::write(&pnpm_rc, "store-dir=~/custom-pnpm-store\n").unwrap();
    assert_eq!(
        command_script(&sandbox, probe, &[&scratch_home]),
        format!(
            "{}|{}|{}|{}|{}|/tmp/host-ssh-agent.sock",
            sandbox.tmp().display(),
            npmrc.display(),
            npm_cache.display(),
            user_home.join("custom-pnpm-store").display(),
            pnpm_cache.display(),
        )
    );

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
