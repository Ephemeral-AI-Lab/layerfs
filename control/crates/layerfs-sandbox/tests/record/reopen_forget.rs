//! Recorded-daemon directory checks and stop identity admission
//! (`record::reopen`), driven through the public record reader so no
//! test-only constructor or field is needed in product code.
use layerfs_home::disk::{self, write_record};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::lifecycle::{boot, force_remove, serve};
use layerfs_sandbox::record::reopen::{recorded_daemon, RecordedDaemon};
use layerfs_sandbox::record::{DaemonRecord, Local};
use layerfs_sandbox::route::machine::Host;
use std::path::{Path, PathBuf};

struct Child(Option<std::process::Child>);

impl Child {
    fn spawn() -> Self {
        Self(Some(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap(),
        ))
    }

    fn process(&self) -> LocalProcess {
        LocalProcess::observe(self.0.as_ref().unwrap().id()).unwrap()
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            child.wait().unwrap();
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("lfs-reopen-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn host(&self, id: &str) -> (Host, String) {
        disk::ensure(&self.0).unwrap();
        let host = force_remove::local_host(&self.0, id).unwrap();
        let name = serve::sandbox_name(host.deploy(), id).unwrap();
        (host, name)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn daemon_dir(host: &Host, root: &Path, id: &str, name: &str) -> PathBuf {
    boot::directory(host.deploy(), id, name, Some(root))
        .unwrap()
        .join("daemon")
        .join("lab")
}

fn record(directory: &Path, name: &str, process: Option<(u32, u64, String)>) -> DaemonRecord {
    DaemonRecord::local(Local {
        platform: "linux".to_owned(),
        name: name.to_owned(),
        container: "cd".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: directory.display().to_string(),
        port: process.as_ref().map(|_| 9),
        process,
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    })
    .of_store("lab", 1)
}

fn read_recorded(
    temp: &Temp,
    id: &str,
    process: (u32, u64, String),
) -> (PathBuf, Result<RecordedDaemon, SdkRefusal>) {
    let (host, name) = temp.host(id);
    let directory = daemon_dir(&host, &temp.0, id, &name);
    std::fs::create_dir_all(&directory).unwrap();
    let value = record(&directory, &name, Some(process));
    write_record(&directory.join("record.json"), &value.to_record()).unwrap();
    let result = recorded_daemon(&host, id, &value);
    (directory, result)
}

#[test]
fn a_reused_pid_is_gone_for_every_stop_without_signalling_it() {
    let temp = Temp::new("reused");
    let mut child = Child::spawn();
    let live = child.process();
    let (directory, recorded) = read_recorded(
        &temp,
        "s1",
        (
            live.pid,
            live.start + 1,
            format!("{:032x}", live.boot.unwrap()),
        ),
    );
    let recorded = recorded.expect("a well-formed daemon record at its own directory");

    assert!(recorded.for_stop().unwrap().is_none());
    assert!(recorded.for_close().unwrap().is_none());
    assert!(
        live.alive(),
        "the process under the reused pid was signalled"
    );
    assert!(directory.join("record.json").is_file());
    child.stop();
}

#[test]
fn unknown_process_identity_refuses_and_retains_files() {
    let temp = Temp::new("unknown");
    let mut child = Child::spawn();
    let live = child.process();
    let (directory, recorded) = read_recorded(
        &temp,
        "s1",
        (live.pid, 0, format!("{:032x}", live.boot.unwrap())),
    );
    let recorded = recorded.expect("a well-formed daemon record at its own directory");
    for result in [recorded.for_stop(), recorded.for_close()] {
        let Err(refusal) = result else {
            panic!("an unknown process identity admitted a stop or delete");
        };
        assert_eq!(refusal.code, "Unavailable", "{}", refusal.message);
    }
    assert!(directory.join("record.json").is_file());
    assert!(live.alive(), "an unknown process was signalled");
    child.stop();
}

#[test]
fn an_unread_daemon_record_is_refused_without_removing_it() {
    let temp = Temp::new("unread");
    let (host, name) = temp.host("s1");
    let directory = daemon_dir(&host, &temp.0, "s1", &name);
    std::fs::create_dir_all(&directory).unwrap();
    let value = record(&directory, &name, None);
    write_record(&directory.join("record.json"), &value.to_record()).unwrap();

    let Err(refusal) = recorded_daemon(&host, "s1", &value) else {
        panic!("an unread daemon record was admitted");
    };
    assert_eq!(refusal.code, "InvalidInput", "{}", refusal.message);
    assert!(directory.join("record.json").is_file());
}

#[test]
fn a_foreign_daemon_directory_is_refused_without_removing_it() {
    let temp = Temp::new("foreign");
    let (host, name) = temp.host("s1");
    let directory = temp.0.join("foreign");
    std::fs::create_dir_all(&directory).unwrap();
    let process = LocalProcess::observe(std::process::id()).unwrap();
    let value = record(
        &directory,
        &name,
        Some((
            process.pid,
            process.start,
            format!("{:032x}", process.boot.unwrap()),
        )),
    );
    write_record(&directory.join("record.json"), &value.to_record()).unwrap();

    let Err(refusal) = recorded_daemon(&host, "s1", &value) else {
        panic!("a foreign daemon directory was admitted");
    };
    assert_eq!(refusal.code, "InvalidInput", "{}", refusal.message);
    assert!(directory.join("record.json").is_file());
    assert!(process.alive());
}
