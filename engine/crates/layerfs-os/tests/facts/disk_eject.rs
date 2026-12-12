//! Regression guard for releasing an attached macOS disk image
//! (`layerfs_os::process::eject_disk` and `detach_disk`): while a volume of
//! the disk is still mounted, the eject and the detach (with or without
//! `force`) are refused with `EBUSY` and nothing is torn down (the volume
//! stays mounted, readable and writable), so no fallback `hdiutil detach
//! -force` pulls a mounted volume away and macOS never shows "Disk Not
//! Ejected Properly"; once the volume is unmounted the detach succeeds and
//! the image leaves `hdiutil info`. macOS only (`main.rs`).
use layerfs_os::process::{
    detach_disk, di2_attach, eject_disk, mount_apfs_volume, mount_table_fast, unmount_path,
};
use nix::libc;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HDIUTIL: &str = "/usr/bin/hdiutil";
const NEWFS_APFS: &str = "/sbin/newfs_apfs";
/// Sparse virtual size of the raw image; only what APFS writes is allocated.
const IMAGE_BYTES: u64 = 512 * 1024 * 1024;
/// The `hdiutil detach` limit handed to `detach_disk`.
const DETACH_LIMIT: Duration = Duration::from_secs(30);

/// Runs `program` once under `limit` (killed and reaped past it): its exit
/// code and combined output.
fn run_within(program: &str, args: &[&str], limit: Duration) -> (Option<i32>, String) {
    let child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => return (None, format!("spawn {program}: {e}")),
    };
    // Drain both pipes off this thread so a long `hdiutil info` cannot block.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_string(&mut text);
            }
            text
        })
    };
    let out = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return (None, format!("wait {program}: {e}"));
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return (None, format!("{program} {args:?} exceeded {limit:?}"));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    (status.code(), format!("{out}{err}"))
}

/// Whether the kernel mount table mounts `vol_dev` (an unreadable table
/// counts as mounted, so cleanup still unmounts and the test still fails).
fn mounted(vol_dev: &str) -> bool {
    let prefix = format!("{vol_dev} on ");
    let Ok(table) = mount_table_fast() else {
        return true;
    };
    table.lines().any(|line| line.starts_with(&prefix))
}

/// Whether `hdiutil info` still lists an image backed by `image`.
fn attached(image: &Path) -> bool {
    let (code, text) = run_within(HDIUTIL, &["info"], Duration::from_secs(15));
    assert_eq!(code, Some(0), "hdiutil info: {text}");
    let image = image.to_string_lossy();
    text.lines()
        .any(|line| line.starts_with("image-path") && line.trim_end().ends_with(&*image))
}

/// Waits up to `limit` for `ready`; a readiness wait, not a retry.
fn wait_until(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Leaves nothing behind whatever the test outcome: unmounts the volume,
/// ejects the disk normally (never `-force`) and removes the directory.
struct Cleanup {
    dir: PathBuf,
    mount_point: PathBuf,
    whole: Option<String>,
    vol: Option<String>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(vol) = &self.vol {
            if mounted(vol) {
                if let Err(e) = unmount_path(&self.mount_point, false) {
                    eprintln!("cleanup: unmount {}: {e}", self.mount_point.display());
                }
            }
        }
        let mut released = true;
        if let Some(whole) = self.whole.take() {
            if Path::new(&whole).exists() {
                if let Err(e) = eject_disk(&whole) {
                    if !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENXIO)) {
                        // One normal detach through diskarbitrationd as the
                        // fallback; never `-force`.
                        let (code, text) =
                            run_within(HDIUTIL, &["detach", &whole], Duration::from_secs(30));
                        if code != Some(0) {
                            released = false;
                            eprintln!("cleanup: eject {whole}: {e}; hdiutil detach: {text}");
                        }
                    }
                }
            }
        }
        if released {
            let _ = fs::remove_dir_all(&self.dir);
        } else {
            eprintln!("cleanup: left {} in place", self.dir.display());
        }
    }
}

#[test]
fn eject_and_detach_refuse_a_disk_whose_volume_is_still_mounted() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "layerfs-eject-guard-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let dir = fs::canonicalize(&dir).unwrap();
    let mount_point = dir.join("mnt");
    fs::create_dir(&mount_point).unwrap();
    let mut guard = Cleanup {
        dir: dir.clone(),
        mount_point: mount_point.clone(),
        whole: None,
        vol: None,
    };

    // Format a sparse raw image as the daemon does: attach it unformatted,
    // `newfs_apfs` the whole disk, eject it (nothing of it is mounted).
    let image = dir.join("img.raw");
    fs::File::create(&image)
        .unwrap()
        .set_len(IMAGE_BYTES)
        .unwrap();
    let image_str = image.to_str().unwrap();
    let (raw_dev, _) = di2_attach(image_str, None, false).expect("attach unformatted image");
    guard.whole = Some(raw_dev.clone());
    let (code, text) = run_within(
        NEWFS_APFS,
        &["-e", "-v", "EjectGuard", &raw_dev],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(0), "newfs_apfs {raw_dev}: {text}");
    eject_disk(&raw_dev).expect("eject the freshly formatted, unmounted image");
    guard.whole = None;
    assert!(
        wait_until(Duration::from_secs(10), || !attached(&image)),
        "formatted image still in hdiutil info"
    );

    // Attach the formatted image and mount its volume with a file in it.
    let (whole, vol) = di2_attach(image_str, None, true).expect("attach formatted image");
    guard.whole = Some(whole.clone());
    let vol = vol.expect("APFS volume device");
    assert!(
        wait_until(Duration::from_secs(5), || Path::new(&vol).exists()),
        "{vol} never appeared"
    );
    mount_apfs_volume(&vol, &mount_point, false, false).expect("mount the volume");
    guard.vol = Some(vol.clone());
    assert!(mounted(&vol), "{vol} not in the mount table after mount");
    let file = mount_point.join("kept.txt");
    fs::write(&file, b"still here").unwrap();

    // The eject is refused while the volume is mounted, and nothing is torn
    // down: the volume stays mounted, readable and writable.
    let refused = eject_disk(&whole);
    assert!(
        refused.is_err(),
        "eject_disk({whole}) ejected a disk whose volume {vol} is mounted"
    );
    let refused = refused.unwrap_err();
    assert_eq!(
        refused.raw_os_error(),
        Some(libc::EBUSY),
        "eject_disk({whole}) with {vol} mounted: {refused}"
    );
    let intact = |after: &str| {
        assert!(mounted(&vol), "{vol} left the mount table after {after}");
        assert!(Path::new(&whole).exists(), "{whole} is gone after {after}");
        assert_eq!(
            fs::read(&file).unwrap(),
            b"still here",
            "kept.txt after {after}"
        );
        let probe = mount_point.join("after.txt");
        fs::write(&probe, after.as_bytes())
            .unwrap_or_else(|e| panic!("volume not writable after {after}: {e}"));
        assert_eq!(fs::read(&probe).unwrap(), after.as_bytes());
        assert!(attached(&image), "image left hdiutil info after {after}");
    };
    intact("a refused eject");

    // The detach is refused the same way, with or without `force`: it never
    // falls back to `hdiutil detach [-force]` while a volume is mounted.
    for force in [false, true] {
        let after = format!("a refused detach (force={force})");
        let refused = detach_disk(&whole, force, DETACH_LIMIT);
        assert!(
            refused.is_err(),
            "detach_disk({whole}, force={force}) detached a disk whose volume {vol} is mounted"
        );
        let refused = refused.unwrap_err();
        assert_eq!(
            refused.raw_os_error(),
            Some(libc::EBUSY),
            "detach_disk({whole}, force={force}) with {vol} mounted: {refused}"
        );
        intact(&after);
    }

    // Once the volume is unmounted the detach succeeds.
    unmount_path(&mount_point, false).expect("unmount the volume");
    assert!(!mounted(&vol), "{vol} still mounted after unmount");
    detach_disk(&whole, false, DETACH_LIMIT).expect("detach the unmounted disk");
    guard.whole = None;
    assert!(
        wait_until(Duration::from_secs(10), || !attached(&image)),
        "image still in hdiutil info after a successful detach"
    );
}
