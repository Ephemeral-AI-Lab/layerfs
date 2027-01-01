//! Real kernel mount tests for kept directory listings (`FOPEN_CACHE_DIR`) and
//! adaptive `READDIRPLUS` (#549).
#![cfg(target_os = "linux")]
use crate::mutating::opcodes;
use crate::rig::{root, Rig};
use layerfs_fuse::request::Opcode;
use nix::{errno::Errno, libc};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, CString},
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

const MANY: usize = 1000;
const LONG_PREFIX_LEN: usize = 248;

struct DirStream(*mut libc::DIR);
impl DirStream {
    fn open(path: &Path) -> Self {
        let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path; closed in Drop.
        let dir = unsafe { libc::opendir(cpath.as_ptr()) };
        assert!(
            !dir.is_null(),
            "opendir {}: {}",
            path.display(),
            Errno::last()
        );
        Self(dir)
    }
    fn next_entry(&mut self) -> Result<Option<(u64, Vec<u8>)>, Errno> {
        loop {
            Errno::clear();
            // SAFETY: open DIR stream; entry bytes copied before next call.
            let entry = unsafe { libc::readdir(self.0) };
            if entry.is_null() {
                return match Errno::last() {
                    Errno::UnknownErrno => Ok(None),
                    err => Err(err),
                };
            }
            // SAFETY: readdir returned a valid entry.
            let d_ino = unsafe { (*entry).d_ino };
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                return Ok(Some((d_ino, name.to_vec())));
            }
        }
    }
    fn tell(&mut self) -> libc::c_long {
        // SAFETY: open DIR stream.
        unsafe { libc::telldir(self.0) }
    }
    fn seek(&mut self, offset: libc::c_long) {
        // SAFETY: open DIR stream.
        unsafe { libc::seekdir(self.0, offset) }
    }
    fn rewind(&mut self) {
        // SAFETY: open DIR stream.
        unsafe { libc::rewinddir(self.0) }
    }
}
impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: opened in `open`, closed once.
        unsafe { libc::closedir(self.0) };
    }
}

fn dir_listing(path: &Path) -> BTreeMap<String, (u64, u64)> {
    let mut out = BTreeMap::new();
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let meta = fs::symlink_metadata(entry.path()).unwrap();
        out.insert(name, (meta.ino(), meta.len()));
    }
    out
}

fn long_name(index: usize) -> String {
    format!("{}{index:07}", "l".repeat(LONG_PREFIX_LEN))
}

#[test]
fn cached_directory_serves_repeat_scans_without_repeat_readdir() {
    let rig = Rig::built("dir-cache-repeat", |source| {
        let d = source.join("big");
        fs::create_dir(&d).unwrap();
        for i in 0..MANY {
            fs::write(d.join(format!("f-{i:04}")), format!("body-{i}\n")).unwrap();
        }
        for i in 0..5 {
            let name = long_name(i);
            assert_eq!(name.len(), 255);
            fs::write(d.join(name), b"long").unwrap();
        }
    });
    let once = rig.mount(1);
    let first = dir_listing(&root(&once).join("big"));
    assert_eq!(first.len(), MANY + 5);
    assert_eq!(rig.harness.mount_work(once.token).terminal, 0);
    let receipt_1 = rig.unmount(&once);
    let counts_1 = opcodes(&receipt_1);
    let frames_1 = counts_1[Opcode::Readdir as usize] + counts_1[Opcode::Readdirplus as usize];
    assert!(frames_1 >= 1, "first scan must read directory: {receipt_1}");
    assert_eq!(
        counts_1[Opcode::Readdirplus as usize],
        0,
        "plain READDIR + FOPEN_CACHE_DIR avoids READDIRPLUS overhead: {receipt_1}"
    );

    let thrice = rig.mount(2);
    let big = root(&thrice).join("big");
    let s1 = dir_listing(&big);
    let s2 = dir_listing(&big);
    let s3 = dir_listing(&big);
    assert_eq!(s1, first);
    assert_eq!(s2, first);
    assert_eq!(s3, first);
    assert_eq!(rig.harness.mount_work(thrice.token).terminal, 0);
    let receipt_3 = rig.unmount(&thrice);
    let counts_3 = opcodes(&receipt_3);
    let frames_3 = counts_3[Opcode::Readdir as usize] + counts_3[Opcode::Readdirplus as usize];
    assert_eq!(
        frames_3, frames_1,
        "2nd and 3rd scans within 60 s must emit 0 repeat READDIR/READDIRPLUS frames (first={frames_1}, thrice={frames_3})"
    );
    assert_eq!(
        counts_3[Opcode::Lookup as usize],
        counts_1[Opcode::Lookup as usize],
        "2nd and 3rd scans within 60 s must emit 0 repeat LOOKUP frames"
    );
    let five = rig.mount(3);
    let big5 = root(&five).join("big");
    for _ in 0..5 {
        assert_eq!(dir_listing(&big5), first);
    }
    let receipt_5 = rig.unmount(&five);
    let counts_5 = opcodes(&receipt_5);
    let nz = |counts: &[u64]| -> Vec<(&str, u64)> {
        Opcode::NAMES
            .iter()
            .copied()
            .zip(counts.iter().copied())
            .filter(|(_, n)| *n > 0)
            .collect()
    };
    eprintln!("DIR_CACHE counts_1={:?}", nz(&counts_1));
    eprintln!("DIR_CACHE counts_3={:?}", nz(&counts_3));
    eprintln!("DIR_CACHE counts_5={:?}", nz(&counts_5));
    let frames_5 = counts_5[Opcode::Readdir as usize] + counts_5[Opcode::Readdirplus as usize];
    assert_eq!(
        frames_5, frames_1,
        "5 scans within 60 s must emit 0 repeat READDIR/READDIRPLUS frames"
    );
    assert_eq!(
        counts_5[Opcode::Lookup as usize],
        counts_1[Opcode::Lookup as usize],
        "5 scans within 60 s must emit 0 repeat LOOKUP frames"
    );
    assert_eq!(
        counts_5[Opcode::Getattr as usize],
        counts_3[Opcode::Getattr as usize],
        "GETATTR must stay O(1) across 3 and 5 scans (no per-file or per-scan growth)"
    );
    assert!(
        counts_3[Opcode::Getattr as usize] <= 2,
        "unexpected GETATTR count: {:?}",
        nz(&counts_3)
    );
    rig.finish();
}

#[test]
fn readdirplus_rewinddir_seekdir_and_long_names_are_exact() {
    let rig = Rig::built("dir-cache-seek-long", |source| {
        let d = source.join("many");
        fs::create_dir(&d).unwrap();
        for i in 0..MANY {
            fs::write(d.join(format!("e-{i:04}")), format!("{i}")).unwrap();
        }
        for i in 0..6 {
            let name = long_name(i);
            assert_eq!(name.len(), 255);
            fs::write(d.join(name), b"long").unwrap();
        }
    });
    let ready = rig.mount(1);
    let many = root(&ready).join("many");
    let mut expected: Vec<String> = (0..MANY).map(|i| format!("e-{i:04}")).collect();
    expected.extend((0..6).map(long_name));
    expected.sort();

    let mut stream = DirStream::open(&many);
    let mut seen = Vec::new();
    let mut inos = BTreeMap::new();
    for _ in 0..100 {
        let (d_ino, name) = stream.next_entry().unwrap().unwrap();
        assert_ne!(
            d_ino,
            0,
            "d_ino must be non-zero for {:?}",
            String::from_utf8_lossy(&name)
        );
        let s = String::from_utf8(name).unwrap();
        inos.insert(s.clone(), d_ino);
        seen.push(s);
    }
    let mark = stream.tell();
    while let Some((d_ino, name)) = stream.next_entry().unwrap() {
        assert_ne!(
            d_ino,
            0,
            "d_ino must be non-zero for {:?}",
            String::from_utf8_lossy(&name)
        );
        let s = String::from_utf8(name).unwrap();
        inos.insert(s.clone(), d_ino);
        seen.push(s);
    }
    let unique: BTreeSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len(), "duplicate entries returned");
    assert_eq!(seen, expected);

    // Every reported d_ino must match symlink_metadata().ino().
    for (name, d_ino) in &inos {
        let meta = fs::symlink_metadata(many.join(name)).unwrap();
        assert_eq!(*d_ino, meta.ino(), "d_ino mismatch for {name}");
    }

    // seekdir back to mark resumes without duplicates or zero d_ino.
    stream.seek(mark);
    let (resumed_ino, resumed_name) = stream.next_entry().unwrap().unwrap();
    let resumed = String::from_utf8(resumed_name).unwrap();
    assert_eq!(resumed, expected[100]);
    assert_ne!(resumed_ino, 0, "seekdir resumed entry has d_ino == 0");
    assert_eq!(resumed_ino, inos[&resumed]);

    // Drop entry/dir cache via a mutation and rewinddir: old offset is retired or listing matches.
    fs::write(many.join("a-first"), b"first").unwrap();
    stream.rewind();
    let mut after_rewind = Vec::new();
    while let Some((d_ino, name)) = stream.next_entry().unwrap() {
        assert_ne!(d_ino, 0);
        after_rewind.push(String::from_utf8(name).unwrap());
    }
    let mut wanted = vec!["a-first".to_owned()];
    wanted.extend(expected);
    assert_eq!(after_rewind, wanted);
    stream.seek(mark);
    assert_eq!(stream.next_entry(), Err(Errno::EINVAL));
    drop(stream);

    let work = rig.harness.mount_work(ready.token);
    assert_eq!(work.terminal, 0);
    rig.unmount(&ready);
    rig.finish();
}

#[test]
fn merge_invalidates_kept_directory_and_respects_outgoing_ttl() {
    let rig = Rig::built("dir-cache-merge", |source| {
        fs::create_dir_all(source.join("d/s0")).unwrap();
        fs::create_dir_all(source.join("d/s1")).unwrap();
        for i in 0..80 {
            fs::write(source.join(format!("d/f{i:04}")), format!("old-{i}\n")).unwrap();
        }
        fs::write(source.join("d/s0/inner"), b"old-s0\n").unwrap();
        fs::write(source.join("d/s1/inner"), b"old-s1\n").unwrap();
    });
    let a = rig.mount(1);
    let b = rig.mount(2);
    let a_dir = root(&a).join("d");

    // Warm A's kept directory cache and dentry/attr cache.
    let before = dir_listing(&a_dir);
    assert_eq!(before.len(), 82);
    assert_eq!(fs::read_to_string(a_dir.join("f0000")).unwrap(), "old-0\n");
    assert_eq!(
        fs::read_to_string(a_dir.join("s0/inner")).unwrap(),
        "old-s0\n"
    );

    // Mutate B: replace f0000, remove f0001, add f_new, replace s0, remove s1.
    let b_dir = root(&b).join("d");
    fs::write(b_dir.join(".tmp"), b"new-and-longer-0\n").unwrap();
    fs::rename(b_dir.join(".tmp"), b_dir.join("f0000")).unwrap();
    fs::remove_file(b_dir.join("f0001")).unwrap();
    fs::write(b_dir.join("f_new"), b"brand-new\n").unwrap();
    fs::remove_dir_all(b_dir.join("s0")).unwrap();
    fs::create_dir(b_dir.join("s0")).unwrap();
    fs::write(b_dir.join("s0/after"), b"new-s0\n").unwrap();
    fs::remove_dir_all(b_dir.join("s1")).unwrap();
    rig.committed(b.token, "B updates directory");

    // A also makes a disjoint edit so Commit performs a real merge.
    fs::write(root(&a).join("own"), b"own\n").unwrap();
    let merged = rig.commit(a.token).unwrap();
    assert!(rig.harness.status(a.token).broken.is_none());
    drop(merged);

    let fresh = rig.mount(3);
    assert_eq!(dir_listing(&a_dir), dir_listing(&root(&fresh).join("d")));
    assert_eq!(
        fs::read_to_string(a_dir.join("f0000")).unwrap(),
        "new-and-longer-0\n"
    );
    assert_eq!(
        fs::read(a_dir.join("f0001")).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        fs::read_to_string(a_dir.join("f_new")).unwrap(),
        "brand-new\n"
    );
    assert_eq!(
        fs::read(a_dir.join("s0/inner")).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        fs::read_to_string(a_dir.join("s0/after")).unwrap(),
        "new-s0\n"
    );
    assert_eq!(
        fs::read_dir(a_dir.join("s1")).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );

    for ready in [&a, &b, &fresh] {
        assert_eq!(rig.harness.mount_work(ready.token).terminal, 0);
        rig.unmount(ready);
    }
    rig.finish();
}
