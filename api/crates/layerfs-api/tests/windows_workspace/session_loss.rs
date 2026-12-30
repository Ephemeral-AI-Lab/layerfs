//! Keep the SDK's original child through loss and settle two independent
//! registrations before handing it to the late UNC observers.
use super::super::local::{new_root, provision};
use super::{address, directory, local_live::mounts, Daemon, Offered};
use layerfs_nfs::LostUnc;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{self, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

// The test actor stops only our own verified service. The SDK still has
// its original child and must independently witness the abnormal exit.
pub(crate) fn interrupt_test_service(service: u32, authenticate: impl FnOnce()) {
    let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let child = Command::new(shell)
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(include_str!("session_loss.ps1"))
        .env("LAYERFS_TEST_OWNER_PID", process::id().to_string())
        .env("LAYERFS_TEST_CHILD_PID", service.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut actor = super::fixture::Process(child);
    let reply = actor.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut line = String::new();
        if BufReader::new(reply).read_line(&mut line).is_ok() {
            let _ = tx.send(line);
        }
    });
    let reply = rx.recv_timeout(Duration::from_secs(8)).unwrap();
    reader.join().unwrap();
    assert_eq!(reply.trim(), format!("pinned {} {service}", process::id()));
    // Both authenticated status calls must still reach this instance
    // while the actor holds its handle. No permission on pipe closure.
    authenticate();
    writeln!(actor.0.stdin.take().unwrap(), "interrupt {service}").unwrap();
    let until = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(status) = actor.0.try_wait().unwrap() {
            assert!(status.success(), "test interrupter failed {status}");
            return;
        }
        assert!(Instant::now() < until, "test interrupter timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "private NTFS, Windows NFS, three loopback slots and local PowerShell"]
fn settle_two_lost_mounts() {
    assert_eq!(
        std::env::var("LAYERFS_TEST_WINDOWS_UNC").as_deref(),
        Ok("default-ids")
    );
    let (root, initial) = provision(&new_root());
    let runtime = directory();
    let (mut owner, driver) = Daemon::local(&root, runtime.join("first"), 194).separate();
    let mut a = Offered::with_controller(&driver, 194, true, driver.config.clone());
    assert_eq!(a.head, initial);
    a.write("receipt.txt", b"committed");
    let saved = a.online(&driver, &["receipt.txt"], "before loss");
    let second = owner.controller(address(195)).unwrap();
    let b = Offered::with_controller(&driver, 195, true, second);
    assert_eq!(b.head, saved);
    assert_ne!(a.ws, b.ws);
    let registrations = mounts(&root, &[&a, &b]);
    assert_ne!(registrations[0], registrations[1]);
    a.write("pending.txt", b"first");
    b.write("pending.txt", b"second");
    a.check("pending.txt", Some(b"first"));
    b.check("pending.txt", Some(b"second"));
    println!("CHECK SDK two registered Windows clients with isolated pending bytes");

    let original = owner.process_id();
    interrupt_test_service(original, || {
        a.status(&driver);
        b.status(&driver);
        println!("CHECK SDK verified both live Workspaces after test process pin");
    });
    let paths = [a.backing(&driver), b.backing(&driver)];
    let bytes = paths.each_ref().map(|p| fs::read(p).unwrap());
    assert!(bytes.iter().all(|file| !file.is_empty()));
    assert_eq!(mounts(&root, &[&a, &b]), registrations);
    assert_eq!(
        owner.release_lost_mount("main", &a.ws).unwrap_err().code,
        "Unresolved"
    );
    assert_eq!(mounts(&root, &[&a, &b]), registrations);
    println!("CHECK SDK wrong Branch left both original registrations intact");
    owner.release_lost_mount("work", &a.ws).unwrap();
    assert_eq!(mounts(&root, &[&b]), [registrations[1]]);
    println!("CHECK SDK released first registration only");
    owner.release_lost_mount("work", &b.ws).unwrap();
    assert!(mounts(&root, &[]).is_empty());
    println!("CHECK SDK released second registration only");

    let mut child = owner.into_service_process();
    assert_eq!(child.id(), original);
    let lost_a = LostUnc::after_exit(&mut child, &a.root, a.port).unwrap();
    let lost_b = LostUnc::after_exit(&mut child, &b.root, b.port).unwrap();
    let mut fresh = Daemon::local(&root, runtime.join("restart"), 196);
    let read = Offered::with_controller(&fresh, 196, false, fresh.config.clone());
    assert_eq!(read.head, saved);
    read.check("receipt.txt", Some(b"committed"));
    read.check("pending.txt", None);
    assert_eq!(mounts(&root, &[&read]).len(), 1);
    println!("CHECK SDK restart recovered Commit without either pending version");
    read.drain(&fresh, "receipt.txt");
    lost_a.wait().unwrap();
    lost_b.wait().unwrap();
    println!("CHECK SDK both lost UNC clients observed independently");
    read.end(&fresh);
    fresh.process.finish().unwrap();
    assert!(mounts(&root, &[]).is_empty());
    for (file, original) in paths.iter().zip(bytes) {
        assert!(fs::read(file).unwrap() == original);
    }
    println!("CHECK SDK no remaining registrations, both lost overlays NOT_CLEANED unchanged");
}
