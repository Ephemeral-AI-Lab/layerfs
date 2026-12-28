//! A single disposable DOS alias in an isolated, preflighted test logon.
//! Only the dedicated opt-in cases may request it; the caller exclusively
//! reserves Y: across the test and rules out persistent mappings first.
use layerfs_os::windows_drive::target;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub struct Alias {
    device: OsString,
}

fn subst() -> Command {
    let system = std::env::var_os("SystemRoot").unwrap();
    let mut command = Command::new(PathBuf::from(&system).join("System32/subst.exe"));
    command
        .env_clear()
        .env("SystemRoot", system)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg("Y:");
    command
}

impl Alias {
    pub fn attach(root: &Path) -> Self {
        assert!(std::env::var("LAYERFS_TEST_WINDOWS_ALIAS").is_ok_and(|x| x == "isolated-Y"));
        let share = root.to_str().unwrap().strip_prefix(r"\\").unwrap();
        assert!(share.starts_with("127.0."));
        assert!(target(b'Y').unwrap().is_none(), "occupied test letter");
        // Resolve the current directory inside subst. Never pass the private
        // export name on the command line.
        assert!(subst()
            .current_dir(root)
            .arg(".")
            .status()
            .unwrap()
            .success());
        let device = target(b'Y').unwrap().unwrap();
        let original = device.to_str().unwrap();
        let spelling = original.strip_suffix('\\').unwrap_or(original);
        assert!(spelling.strip_prefix(r"\??\UNC\") == Some(share));
        Self { device }
    }
}

impl Drop for Alias {
    fn drop(&mut self) {
        let released = target(b'Y').is_ok_and(|v| v.as_ref() == Some(&self.device))
            && subst().arg("/D").status().is_ok_and(|v| v.success())
            && target(b'Y').is_ok_and(|v| v.is_none());
        println!("CHECK isolated Y alias released {released}");
        if !std::thread::panicking() {
            assert!(released);
        }
    }
}
