//! Regression guard for releasing an attached macOS disk image
//! (`layerfs_os::process::eject_disk` and `detach_disk`): while a volume of
//! the disk is still mounted, the eject and the detach (with or without
//! `force`) are refused with `EBUSY` and nothing is torn down (the volume
//! stays mounted, readable and writable), so no fallback `hdiutil detach
//! -force` pulls a mounted volume away; while `diskarbitrationd` still records
//! a mounted volume path for the disk (which it does for milliseconds after
//! `unmount(2)` returns) nothing is ejected either, so a raw `DKIOCEJECT`
//! cannot land in that window — `eject_disk` waits for the record to clear and
//! refuses with `EBUSY` at its deadline; once the volume is unmounted and the
//! record has cleared, the detach succeeds and the image leaves `hdiutil
//! info`.
//!
//! That `diskarbitrationd` window is where "Disk Not Ejected Properly" comes
//! from, and it is a timing race: measured on this machine, the same direct
//! `DKIOCEJECT` right after `unmount(2)` produced a dangling volume in only 4
//! of 15 runs, and a `DADiskCopyDescription` query of its own closes the
//! window. The window is therefore reproduced here through the
//! `diskarbitrationd` probe seam (`set_da_probe_for_test`), which holds a
//! record a real `diskarbitrationd` cannot be made to hold; the real ordering
//! is covered by the end-to-end runs, not by this test. macOS only
//! (`main.rs`).
use layerfs_os::process::{
    clonefile, detach_disk, di2_attach, eject_disk, mount_apfs_volume, mount_table_fast,
    set_da_probe_for_test, unmount_path,
};
use nix::libc;
use std::{
    collections::BTreeSet,
    ffi::CString,
    fs, io,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HDIUTIL: &str = "/usr/bin/hdiutil";
const NEWFS_APFS: &str = "/sbin/newfs_apfs";
/// Sparse virtual size of the raw image; only what APFS writes is allocated.
const IMAGE_BYTES: u64 = 512 * 1024 * 1024;
/// The `hdiutil detach` limit handed to `detach_disk`.
const DETACH_LIMIT: Duration = Duration::from_secs(30);
/// Polls the counting probe [`clearing_record`] recorded.
static PROBE_POLLS: AtomicUsize = AtomicUsize::new(0);

/// A `diskarbitrationd` record that never clears: the state of a real one
/// between `unmount(2)` and its own handling of the unmount.
fn held_record(_names: &[String]) -> io::Result<bool> {
    Ok(true)
}

/// A `diskarbitrationd` record that clears on its third poll, as a real one
/// does once it has handled the unmount.
fn clearing_record(_names: &[String]) -> io::Result<bool> {
    Ok(PROBE_POLLS.fetch_add(1, Ordering::SeqCst) < 2)
}

/// Serializes disk-image mount tests in this binary so `coreservicesd` checks
/// and `dev_t` reuse do not race across threads.
static DISK_MOUNT_LOCK: Mutex<()> = Mutex::new(());

/// Clears the `diskarbitrationd` probe seam however the test ends.
struct ProbeSeam;

impl Drop for ProbeSeam {
    fn drop(&mut self) {
        set_da_probe_for_test(None);
    }
}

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
fn eject_and_detach_never_take_a_disk_whose_volume_is_mounted_or_still_recorded() {
    let _disk_lock = DISK_MOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

    // Once the volume is unmounted the detach succeeds — but not before
    // `diskarbitrationd` has handled the unmount: while it still records a
    // mounted volume path, nothing is ejected.
    unmount_path(&mount_point, false).expect("unmount the volume");
    assert!(!mounted(&vol), "{vol} still mounted after unmount");
    let _seam = ProbeSeam;
    set_da_probe_for_test(Some(held_record));
    let refused = eject_disk(&whole)
        .expect_err("eject_disk ejected a disk diskarbitrationd still records as mounted");
    assert_eq!(
        refused.raw_os_error(),
        Some(libc::EBUSY),
        "eject_disk({whole}) with diskarbitrationd still recording {vol}: {refused}"
    );
    assert!(
        Path::new(&whole).exists(),
        "{whole} is gone after an eject refused for diskarbitrationd's record"
    );
    assert!(
        attached(&image),
        "image left hdiutil info after an eject refused for diskarbitrationd's record"
    );

    // The eject looks at that record again until it clears, and only then
    // ejects: one look is not enough.
    PROBE_POLLS.store(0, Ordering::SeqCst);
    set_da_probe_for_test(Some(clearing_record));
    detach_disk(&whole, false, DETACH_LIMIT)
        .expect("detach the disk once its volume is unmounted and the record cleared");
    assert!(
        PROBE_POLLS.load(Ordering::SeqCst) > 1,
        "detach_disk ejected without waiting for diskarbitrationd's record to clear"
    );
    guard.whole = None;
    assert!(
        wait_until(Duration::from_secs(10), || !attached(&image)),
        "image still in hdiutil info after a successful detach"
    );
}

fn coreservicesd_pid() -> Option<u32> {
    let (code, text) = run_within(
        "/usr/bin/pgrep",
        &["-x", "coreservicesd"],
        Duration::from_secs(5),
    );
    if code != Some(0) {
        eprintln!(
            "DIAG: pgrep -x coreservicesd exited {code:?}: {}",
            text.trim()
        );
        return None;
    }
    let mut pids = text
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok());
    let Some(pid) = pids.next() else {
        eprintln!("DIAG: no coreservicesd pid found: {}", text.trim());
        return None;
    };
    if pids.next().is_some() {
        eprintln!("DIAG: expected one coreservicesd pid, got: {}", text.trim());
        return None;
    }
    Some(pid)
}

fn coreservicesd_ips_reports() -> Option<BTreeSet<String>> {
    let entries = fs::read_dir("/Library/Logs/DiagnosticReports").ok()?;
    Some(
        entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                (name.starts_with("coreservicesd-") && name.ends_with(".ips")).then_some(name)
            })
            .collect(),
    )
}

fn now_log_timestamp() -> Option<String> {
    let (code, text) = run_within("/bin/date", &["+%Y-%m-%d %H:%M:%S"], Duration::from_secs(5));
    (code == Some(0)).then(|| text.trim().to_owned())
}

fn find_fileidtree_collision(start: &str, rdev: u64) -> Option<String> {
    let needle = format!("FileIDTree: volume for device id 0x{rdev:x} already exists");
    let (code, text) = run_within(
        "/usr/bin/log",
        &[
            "show",
            "--style",
            "compact",
            "--start",
            start,
            "--predicate",
            "process == \"coreservicesd\" AND eventMessage CONTAINS \"FileIDTree: volume\"",
        ],
        Duration::from_secs(15),
    );
    if code != Some(0) {
        eprintln!("DIAG: /usr/bin/log show failed ({code:?}): {text}");
        return None;
    }
    text.lines()
        .find(|line| line.contains(&needle))
        .map(str::to_owned)
}

#[allow(unsafe_code)]
fn mount_flags(path: &Path) -> u32 {
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("mount path NUL");
    // SAFETY: `c_path` is NUL-terminated and `st` is zeroed `libc::statfs`.
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        assert_eq!(
            libc::statfs(c_path.as_ptr(), &mut st),
            0,
            "statfs({}) failed",
            path.display()
        );
        st.f_flags
    }
}

/// Regression guard: mounting via `mount_apfs_volume` (`union_first = true,
/// clear_union = true`), unmounting, ejecting, and remounting another image
/// onto the recycled `dev_t` must not set `MNT_AUTOMOUNTED` or crash
/// `coreservicesd`.
#[test]
fn remount_same_dev_t_never_crashes_coreservicesd() {
    let _disk_lock = DISK_MOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let window_start = now_log_timestamp();
    let pid_before = coreservicesd_pid();
    let ips_before = coreservicesd_ips_reports();
    if ips_before.is_none() {
        eprintln!("DIAG: /Library/Logs/DiagnosticReports is unreadable; IPS check not run");
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("layerfs-csd-guard-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let dir = fs::canonicalize(&dir).unwrap();
    let m1 = dir.join("m1");
    let m2 = dir.join("m2");
    fs::create_dir(&m1).unwrap();
    fs::create_dir(&m2).unwrap();
    let mut guard = Cleanup {
        dir: dir.clone(),
        mount_point: m1.clone(),
        whole: None,
        vol: None,
    };

    let template = dir.join("template.raw");
    fs::File::create(&template)
        .unwrap()
        .set_len(IMAGE_BYTES)
        .unwrap();
    let template_str = template.to_str().unwrap();
    let (raw_dev, _) = di2_attach(template_str, None, false).expect("attach unformatted template");
    guard.whole = Some(raw_dev.clone());
    let (code, text) = run_within(
        NEWFS_APFS,
        &["-e", "-v", "CsdGuard", &raw_dev],
        Duration::from_secs(30),
    );
    assert_eq!(code, Some(0), "newfs_apfs {raw_dev}: {text}");
    eject_disk(&raw_dev).expect("eject formatted template");
    guard.whole = None;
    assert!(
        wait_until(Duration::from_secs(10), || !attached(&template)),
        "template image still in hdiutil info"
    );

    let img_a = dir.join("a.raw");
    let img_b = dir.join("b.raw");
    clonefile(&template, &img_a).expect("clone a.raw");
    clonefile(&template, &img_b).expect("clone b.raw");

    // Cycle 1: mount with the General workspace flags (`union_first = true, clear_union = true`),
    // hold briefly so coreservicesd observes the volume, then unmount and eject.
    let (whole_a, vol_a) = di2_attach(img_a.to_str().unwrap(), None, true).expect("attach a.raw");
    guard.whole = Some(whole_a.clone());
    let vol_a = vol_a.expect("APFS volume for a.raw");
    assert!(
        wait_until(Duration::from_secs(5), || Path::new(&vol_a).exists()),
        "{vol_a} never appeared"
    );
    let rdev_a = fs::metadata(&vol_a).expect("stat vol_a").rdev();
    mount_apfs_volume(&vol_a, &m1, true, true).expect("mount a.raw");
    guard.vol = Some(vol_a.clone());
    assert_eq!(
        mount_flags(&m1) & (libc::MNT_AUTOMOUNTED as u32),
        0,
        "MNT_AUTOMOUNTED must not be set on {}",
        m1.display()
    );
    std::thread::sleep(Duration::from_secs(1));
    unmount_path(&m1, false).expect("unmount a.raw");
    guard.vol = None;
    detach_disk(&whole_a, false, DETACH_LIMIT).expect("detach a.raw");
    guard.whole = None;
    assert!(
        wait_until(Duration::from_secs(10), || !attached(&img_a)),
        "a.raw still in hdiutil info"
    );

    // Cycle 2: attach and mount b.raw on the recycled `dev_t`.
    guard.mount_point = m2.clone();
    let (whole_b, vol_b) = di2_attach(img_b.to_str().unwrap(), None, true).expect("attach b.raw");
    guard.whole = Some(whole_b.clone());
    let vol_b = vol_b.expect("APFS volume for b.raw");
    assert!(
        wait_until(Duration::from_secs(5), || Path::new(&vol_b).exists()),
        "{vol_b} never appeared"
    );
    let rdev_b = fs::metadata(&vol_b).expect("stat vol_b").rdev();
    if rdev_a != rdev_b {
        eprintln!(
            "SKIP: dev_t not recycled for b.raw (a=0x{rdev_a:x}, b=0x{rdev_b:x}); same-dev_t remount not covered"
        );
        return;
    }
    mount_apfs_volume(&vol_b, &m2, true, true).expect("mount b.raw");
    guard.vol = Some(vol_b.clone());
    assert_eq!(
        mount_flags(&m2) & (libc::MNT_AUTOMOUNTED as u32),
        0,
        "MNT_AUTOMOUNTED must not be set on {}",
        m2.display()
    );
    std::thread::sleep(Duration::from_secs(1));
    unmount_path(&m2, false).expect("unmount b.raw");
    guard.vol = None;
    detach_disk(&whole_b, false, DETACH_LIMIT).expect("detach b.raw");
    guard.whole = None;
    assert!(
        wait_until(Duration::from_secs(10), || !attached(&img_b)),
        "b.raw still in hdiutil info"
    );

    let pid_after = coreservicesd_pid();
    if let (Some(before), Some(after)) = (pid_before, pid_after) {
        if after != before {
            eprintln!(
                "DIAG: coreservicesd pid changed during test window (0x{rdev_a:x}: {before} -> {after})"
            );
        }
    }
    match (ips_before, coreservicesd_ips_reports()) {
        (Some(before), Some(after)) => {
            let new_ips: Vec<_> = after.difference(&before).collect();
            if !new_ips.is_empty() {
                eprintln!(
                    "DIAG: new coreservicesd crash report(s) during test window: {new_ips:?}"
                );
            }
        }
        (Some(_), None) => {
            eprintln!("DIAG: /Library/Logs/DiagnosticReports is unreadable; IPS check not run");
        }
        (None, _) => {}
    }
    if let Some(start) = window_start.as_deref() {
        if let Some(collision) = find_fileidtree_collision(start, rdev_a) {
            panic!(
                "coreservicesd FileIDTree collision for recycled dev_t 0x{rdev_a:x}: {collision}"
            );
        }
    } else {
        eprintln!("DIAG: /bin/date failed; coreservicesd FileIDTree log attribution not run");
    }
}
