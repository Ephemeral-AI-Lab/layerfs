//! macOS APFSX Unicode filename synthesis and priming guards (MACOPT-01).
use layerfs_daemon::{
    application::internals::apfs::{enable_cold_nfs, synthesize_to_raw},
    store::CommitOptions,
    workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service},
    Owner,
};
use layerfs_history::{
    BranchId, CommitOutcome, ForkRequest, ForkSource, HistoryName, LayerStackId, WorkspaceId,
};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_store_service::{filesystem::change::mutation::Mutation, store::BindRequest};
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

struct MountGuard<'a> {
    service: &'a Service,
    token: Option<WorkspaceToken>,
}

impl Drop for MountGuard<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _ = self
                .service
                .execute_control(&Request::Unmount(UnmountControl {
                    token,
                    discard: true,
                }));
        }
    }
}

fn start_apfs_service(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    mounts: PathBuf,
    apfs_cache: PathBuf,
    apfs_work: PathBuf,
    cold_nfs: bool,
) -> Service {
    fs::create_dir_all(&mounts).unwrap();
    let noop = Helper(vec!["/usr/bin/true".into()]);
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let mut cfg = ExportServingConfig::new(
        mounts,
        uid,
        gid,
        Mounter {
            mount: noop.clone(),
            unmount: noop.clone(),
            force: noop,
            ..Mounter::host()
        },
    );
    cfg.enable_apfs(apfs_cache, apfs_work);
    if cold_nfs {
        enable_cold_nfs(&mut cfg);
    }
    let export = Arc::new(ExportServing::start(cfg));
    Service::with_export(store.clone(), owner, export)
}

fn mount_ws(service: &Service, branch: BranchId, tag: u8) -> (MountGuard<'_>, PathBuf) {
    let Reply::Bound { token, .. } = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let guard = MountGuard {
        service,
        token: Some(token),
    };
    let Reply::Ready(ready) = service
        .execute_control(&Request::Attach(token))
        .unwrap()
        .reply
    else {
        panic!("expected Ready reply");
    };
    (guard, PathBuf::from(&ready.directory))
}

fn commit_ws(service: &Service, token: WorkspaceToken, msg: &str) {
    let reply = service
        .execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: Some(msg.into()),
            caller: None,
            expected: None,
        }))
        .unwrap()
        .reply;
    assert!(
        matches!(reply, Reply::Committed(CommitOutcome::Committed { .. })),
        "commit {msg} failed: {reply:?}"
    );
}

fn unmount_ws(mut guard: MountGuard<'_>, discard: bool) {
    let token = guard.token.expect("active mount token");
    let reply = guard
        .service
        .execute_control(&Request::Unmount(UnmountControl { token, discard }))
        .unwrap()
        .reply;
    assert!(
        matches!(reply, Reply::Unmounted(_)),
        "expected Unmounted (discard={discard}), got {reply:?}"
    );
    guard.token = None;
}

fn commit_store_files(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    branch: BranchId,
    tag: u8,
    mtime_sec: Option<i64>,
    files: &[(&str, &[u8])],
) {
    let bound = store
        .bind(
            owner.client(),
            BindRequest {
                branch,
                workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace;
    let mut m = Mutation::new(&bound).unwrap();
    if let Some(sec) = mtime_sec {
        m.now = layerfs_vfs::Time {
            seconds: sec,
            nanoseconds: 0,
        };
    }
    for &(path, bytes) in files {
        m.write(path, bytes, None).unwrap();
    }
    m.finish().unwrap();
    let outcome = bound
        .commit_captured(&CommitOptions {
            message: Some("seed-direct".to_owned()),
            ..Default::default()
        })
        .unwrap();
    assert!(
        matches!(outcome.history, Some(CommitOutcome::Committed { .. })),
        "direct store commit failed: {:?}",
        outcome.history
    );
    bound.close().unwrap();
}

fn run_fsck(img: &Path) {
    let out = Command::new("/sbin/fsck_apfs")
        .arg("-n")
        .arg(img)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fsck_apfs -n failed on {}: {}{}",
        img.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn mount_fstype(dir: &Path) -> String {
    let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let out = Command::new("/sbin/mount").output().unwrap();
    let needle = format!(" on {} (", real.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.contains(&needle))
        .unwrap_or_default()
        .to_owned()
}

fn attached_images_under(root: &Path) -> Vec<String> {
    let out = Command::new("/usr/bin/hdiutil")
        .arg("info")
        .output()
        .unwrap();
    let needle = root.to_string_lossy();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("image-path") && line.contains(needle.as_ref()))
        .map(str::to_owned)
        .collect()
}

fn cached_raw_files(roots_dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(roots_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("raw"))
        .collect()
}

fn wait_for_cached_raw(roots_dir: &Path, limit: Duration) -> Option<PathBuf> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        for raw in cached_raw_files(roots_dir) {
            if raw.with_extension("manifest").is_file() {
                return Some(raw);
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

fn wait_for_file(path: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if path.is_file() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

fn synthesize_branch_to_raw(
    service: &Service,
    branch: BranchId,
    tag: u8,
    apfs_cache: &Path,
    apfs_work: &Path,
    dst_raw: &Path,
) -> bool {
    let Reply::Bound { token, .. } = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let ok = {
        let op = service.operation(token).unwrap();
        let base = op.workspace().base().unwrap();
        synthesize_to_raw(apfs_cache, apfs_work, dst_raw, &base, op.ports()).unwrap()
    };
    let _ = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .unwrap();
    ok
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("/usr/bin/git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(dir)
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn macopt01_unicode_synth_passes_fsck_lookup_case_git_and_wal() {
    let f = crate::fixture::Fixture::new("apfs-macopt01-utf8");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let files: Vec<(&str, &[u8])> = vec![
        ("设计—说明.md", b"em-dash\n"),
        ("sub/a–b.md", b"en-dash\n"),
        ("待办….md", b"ellipsis\n"),
        ("“标题”.md", b"double-quotes\n"),
        ("‘单引’.md", b"single-quotes\n"),
        ("《书名》.md", b"book-quotes\n"),
        (
            "Screenshot 2026-12-13 at 10.00.00\u{202F}AM.png",
            b"nnbsp\n",
        ),
        ("caf\u{00E9}.md", b"nfc-cafe\n"),
        ("CAF\u{00C9}.md", b"upper-cafe\n"),
        ("re\u{0301}sume\u{0301}.md", b"nfd-resume\n"),
        ("order_a\u{0302}\u{0323}.md", b"ccc-order\n"),
        ("\u{00DC}.md", b"upper-umlaut\n"),
        ("\u{00FC}.md", b"lower-umlaut\n"),
        ("Case.txt", b"UPPER\n"),
        ("case.txt", b"lower\n"),
        ("kana/あいう.txt", b"hiragana\n"),
        ("kana/がぎぐぱ.txt", b"hiragana-dakuten\n"),
        ("kana/カタカナガギグパ.txt", b"katakana-dakuten\n"),
        ("hangul/한글테스트.txt", b"hangul-syllables\n"),
        ("jamo/\u{1112}\u{1161}\u{11AB}.txt", b"hangul-jamo\n"),
        ("emoji/🚀.md", b"rocket\n"),
        ("emoji/❤️.md", b"heart-vs16\n"),
        ("emoji/👨‍👩‍👧‍👦.md", b"family-zwj\n"),
        ("emoji/👍🏽.md", b"skin-tone\n"),
        ("emoji/🇨🇳.md", b"flag\n"),
        ("emoji/🫠.md", b"uni14-emoji\n"),
        ("目录—中文/子“目录”/🚀说明….txt", b"nested-unicode\n"),
        // 22-bit APFSX NFD hash-collision pairs (different lengths & UTF-8 vs NFD order).
        ("collision/caf\u{00E9}_fu0luzj4", b"col1-nfc\n"),
        ("collision/cafz_jehlycg6", b"col1-ascii\n"),
        ("collision/\u{00E9}_35ykmutx", b"col2-nfc\n"),
        ("collision/f_yzxascn3", b"col2-ascii\n"),
        ("collision/z_rg8a", b"col3-short-high\n"),
        ("collision/a_5j6ng4ia", b"col3-long-low\n"),
    ];

    // 1. Seed the repository with all Unicode files, enough extra Unicode entries
    //    to force a multi-level FSROOT B-tree, and a real `.git` repo.
    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g_seed, p_seed) = mount_ws(&svc_seed, branch, 11);
    let _ = fs::remove_dir_all(p_seed.join(".git"));
    for &(rel, body) in &files {
        let full = p_seed.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, body).unwrap();
    }
    fs::create_dir_all(p_seed.join("bulk—多级")).unwrap();
    for i in 0..120u32 {
        fs::write(
            p_seed.join(format!("bulk—多级/项目—{i:03}…caf\u{00E9}_🚀.txt")),
            format!("bulk-{i}\n"),
        )
        .unwrap();
    }
    run_git(&p_seed, &["init", "-q"]);
    run_git(&p_seed, &["config", "user.email", "test@example.com"]);
    run_git(&p_seed, &["config", "user.name", "Test"]);
    run_git(&p_seed, &["add", "."]);
    run_git(&p_seed, &["commit", "-q", "-m", "unicode seed"]);
    commit_ws(&svc_seed, g_seed.token.unwrap(), "seed-unicode");
    unmount_ws(g_seed, true);

    // 2. Direct pre-mount synthesis MUST succeed and pass `fsck_apfs -n`.
    let pre_raw = f.host.directory.join("unicode_pre.raw");
    assert!(
        synthesize_branch_to_raw(&svc_seed, branch, 12, &apfs_cache, &apfs_work, &pre_raw),
        "Unicode root must be synthesized directly without falling back"
    );
    run_fsck(&pre_raw);
    let _ = fs::remove_file(&pre_raw);
    drop(svc_seed);

    // 3. Cold first mount of this small Unicode repo lands directly on APFSX,
    //    clean unmount promotes a cached APFSX image that passes `fsck_apfs -n`,
    //    and second mount lands on warm APFSX with intact lookup, case-sensitivity, git, and WAL.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work.clone(),
        true,
    );
    let (g1, p1) = mount_ws(&svc, branch, 13);
    assert!(
        mount_fstype(&p1).contains("(apfs,"),
        "first cold mount of small Unicode repo must land directly on APFSX, got: {}",
        mount_fstype(&p1)
    );
    unmount_ws(g1, false);
    let promoted = wait_for_cached_raw(&apfs_cache.join("roots"), Duration::from_secs(6))
        .expect("clean unmount must promote cached APFSX image for Unicode repo");
    run_fsck(&promoted);

    let (g2, p2) = mount_ws(&svc, branch, 14);
    assert!(
        mount_fstype(&p2).contains("(apfs,"),
        "second mount after priming must stay on APFSX, got: {}",
        mount_fstype(&p2)
    );

    for &(rel, expected) in &files {
        let got = fs::read(p2.join(rel))
            .unwrap_or_else(|e| panic!("failed reading {rel:?} on synthesized APFSX: {e}"));
        assert_eq!(got, expected, "content mismatch for {rel:?}");
    }
    for i in [0u32, 59, 119] {
        assert_eq!(
            fs::read(p2.join(format!("bulk—多级/项目—{i:03}…cafe\u{0301}_🚀.txt"))).unwrap(),
            format!("bulk-{i}\n").into_bytes()
        );
    }
    // Normalization-insensitive cross-form lookup (NFC <-> NFD, combining reorder).
    assert_eq!(fs::read(p2.join("cafe\u{0301}.md")).unwrap(), b"nfc-cafe\n");
    assert_eq!(
        fs::read(p2.join("r\u{00E9}sum\u{00E9}.md")).unwrap(),
        b"nfd-resume\n"
    );
    assert_eq!(
        fs::read(p2.join("order_a\u{0323}\u{0302}.md")).unwrap(),
        b"ccc-order\n"
    );
    assert_eq!(
        fs::read(p2.join("kana/か\u{3099}き\u{3099}く\u{3099}は\u{309A}.txt")).unwrap(),
        b"hiragana-dakuten\n"
    );
    assert_eq!(fs::read(p2.join("jamo/한.txt")).unwrap(), b"hangul-jamo\n");
    // Case-sensitivity preserved.
    assert_eq!(fs::read(p2.join("Case.txt")).unwrap(), b"UPPER\n");
    assert_eq!(fs::read(p2.join("case.txt")).unwrap(), b"lower\n");
    assert_eq!(
        fs::read(p2.join("CAF\u{00C9}.md")).unwrap(),
        b"upper-cafe\n"
    );
    assert_eq!(fs::read(p2.join("caf\u{00E9}.md")).unwrap(), b"nfc-cafe\n");
    assert_eq!(
        fs::read(p2.join("Caf\u{00E9}.md")).unwrap_err().kind(),
        ErrorKind::NotFound,
        "APFSX must remain case-sensitive"
    );

    // Git status works cleanly over synthesized Unicode APFSX tree.
    let status = run_git(&p2, &["-c", "core.quotepath=false", "status", "-s"]);
    assert!(
        status.trim().is_empty(),
        "expected clean git status on synthesized APFSX, got: {status:?}"
    );

    // SQLite WAL works on APFSX.
    let sql = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p2.join("wal_check.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE t(v); INSERT INTO t VALUES (42); SELECT v FROM t;")
        .output()
        .unwrap();
    assert!(
        sql.status.success(),
        "sqlite WAL failed: {}",
        String::from_utf8_lossy(&sql.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&sql.stdout), "wal\n42\n");

    // Mutate and commit Unicode files on synthesized APFSX, then verify on fresh mount.
    fs::write(p2.join("设计—说明.md"), b"em-dash-v2\n").unwrap();
    fs::write(p2.join("emoji/✨.md"), b"sparkles\n").unwrap();
    commit_ws(&svc, g2.token.unwrap(), "edit-unicode");
    unmount_ws(g2, false);

    // Remove the WAL db from the branch check isn't needed; re-mount directly on APFSX (WAL present).
    let (g3, p3) = mount_ws(&svc, branch, 15);
    assert!(mount_fstype(&p3).contains("(apfs,"));
    assert_eq!(fs::read(p3.join("设计—说明.md")).unwrap(), b"em-dash-v2\n");
    assert_eq!(fs::read(p3.join("emoji/✨.md")).unwrap(), b"sparkles\n");
    unmount_ws(g3, true);

    drop(svc);
    assert!(attached_images_under(&f.host.directory).is_empty());
    f.cleanup();
}

#[test]
fn macopt01_prime_negative_mtime_materializes_without_64g_retry() {
    let f = crate::fixture::Fixture::new("apfs-macopt01-negmtime");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let bulk = vec![0u8; 33 * 1024 * 1024];
    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        branch,
        21,
        Some(-10),
        &[
            ("/sub/old.txt", b"pre-1970\n"),
            ("/sub/bulk.bin", &bulk),
            ("/设计—说明.md", b"with-neg-mtime\n"),
        ],
    );
    drop(bulk);

    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache.clone(),
        apfs_work.clone(),
        true,
    );
    let pre_raw = f.host.directory.join("neg_pre.raw");
    assert!(
        !synthesize_branch_to_raw(&svc, branch, 22, &apfs_cache, &apfs_work, &pre_raw),
        "negative mtime root must stay outside B-tree synthetic subset"
    );
    let _ = fs::remove_dir_all(&apfs_cache);

    let (g1, p1) = mount_ws(&svc, branch, 23);
    assert!(
        !mount_fstype(&p1).contains("(apfs,"),
        "first cold mount should route to NFS"
    );
    let promoted = wait_for_cached_raw(&apfs_cache.join("roots"), Duration::from_secs(8))
        .expect("background prime must materialize small unsynthesizable root into apfs-cache");
    assert!(
        !apfs_cache.join("template-16g.raw").exists(),
        "default 64 GiB template.raw path must not build legacy 16 GiB template-16g.raw"
    );
    assert!(
        apfs_cache.join("template.raw").is_file(),
        "expected default 64 GiB template.raw to be created"
    );
    assert_eq!(
        fs::metadata(&promoted).unwrap().len(),
        64 * 1024 * 1024 * 1024,
        "materialized prime image must have 64 GiB virtual capacity"
    );
    run_fsck(&promoted);
    unmount_ws(g1, true);

    let (g2, p2) = mount_ws(&svc, branch, 24);
    assert!(
        mount_fstype(&p2).contains("(apfs,"),
        "second mount after materialize prime must land on APFSX, got: {}",
        mount_fstype(&p2)
    );
    assert_eq!(fs::read(p2.join("sub/old.txt")).unwrap(), b"pre-1970\n");
    assert_eq!(
        fs::read(p2.join("设计—说明.md")).unwrap(),
        b"with-neg-mtime\n"
    );
    let sql = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p2.join("wal.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE t(v); INSERT INTO t VALUES (1); SELECT v FROM t;")
        .output()
        .unwrap();
    assert!(sql.status.success());
    assert_eq!(String::from_utf8_lossy(&sql.stdout), "wal\n1\n");
    unmount_ws(g2, true);

    drop(svc);
    assert!(attached_images_under(&f.host.directory).is_empty());
    f.cleanup();
}

#[test]
fn macopt01_prime_incompatible_root_skips_64g_and_remount_rewalk() {
    let f = crate::fixture::Fixture::new("apfs-macopt01-incompat");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let stack = LayerStackId::from_bytes(f.host.project.manifest.stack).unwrap();

    let base_layer = f
        .installed
        .opened
        .store
        .history()
        .branch(branch)
        .unwrap()
        .unwrap()
        .base_layer;
    // Fork a second branch to test Unicode noncharacter (`U+FDD0`) refusal too.
    let nonchar_branch = BranchId::from_authority([35; 16]);
    f.installed
        .opened
        .store
        .history()
        .fork(&ForkRequest {
            stack,
            branch: nonchar_branch,
            name: HistoryName::new("nonchar").unwrap(),
            source: ForkSource::Layer(base_layer),
        })
        .unwrap();

    // Branch 1: canonically equivalent siblings in the same directory (NFC + NFD).
    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        branch,
        31,
        None,
        &[
            ("/sub/caf\u{00E9}.md", b"nfc\n"),
            ("/sub/cafe\u{0301}.md", b"nfd\n"),
        ],
    );
    // Branch 2: Unicode noncharacter `U+FDD0` rejected by macOS APFS with EILSEQ.
    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        nonchar_branch,
        32,
        None,
        &[("/sub/bad_\u{FDD0}.txt", b"nonchar\n")],
    );

    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache.clone(),
        apfs_work.clone(),
        true,
    );

    let pre1 = f.host.directory.join("col_pre.raw");
    assert!(
        !synthesize_branch_to_raw(&svc, branch, 33, &apfs_cache, &apfs_work, &pre1),
        "canonically colliding sibling names must not synthesize into APFSX"
    );
    let pre2 = f.host.directory.join("nc_pre.raw");
    assert!(
        !synthesize_branch_to_raw(&svc, nonchar_branch, 34, &apfs_cache, &apfs_work, &pre2),
        "Unicode noncharacter filename must not synthesize into APFSX"
    );

    let _ = fs::remove_dir_all(&apfs_cache);
    let tpl_16g = apfs_cache.join("template-16g.raw");
    let tpl_64g = apfs_cache.join("template.raw");

    // Mount 1: attempts synthesis once (creates 64G template.raw), must NOT create 16G template-16g.raw.
    let (g1, p1) = mount_ws(&svc, branch, 36);
    assert!(!mount_fstype(&p1).contains("(apfs,"));
    assert!(
        wait_for_file(&tpl_64g, Duration::from_secs(5)),
        "expected first prime attempt to load 64G template.raw"
    );
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        !tpl_16g.exists(),
        "APFS-incompatible root must not fall back to template-16g.raw"
    );
    assert!(
        cached_raw_files(&apfs_cache.join("roots")).is_empty(),
        "APFS-incompatible root must not promote a broken materialized image"
    );

    // Delete 64G template so any second prime attempt would visibly recreate it on disk.
    fs::remove_file(&tpl_64g).unwrap();
    unmount_ws(g1, true);

    // Mount 2 of the same root in the same daemon must skip priming immediately (zero re-walk).
    let (g2, p2) = mount_ws(&svc, branch, 37);
    assert!(!mount_fstype(&p2).contains("(apfs,"));
    std::thread::sleep(Duration::from_millis(450));
    assert!(
        !tpl_64g.exists(),
        "remount of an incompatible root must not re-walk or reload template.raw"
    );
    assert!(
        !tpl_16g.exists(),
        "remount of an incompatible root must not load template-16g.raw"
    );
    unmount_ws(g2, true);

    drop(svc);
    assert!(attached_images_under(&f.host.directory).is_empty());
    f.cleanup();
}

#[test]
fn macopt01_prime_busy_detach_does_not_leak() {
    let f = crate::fixture::Fixture::new("apfs-macopt01-prime-busy");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let mut owned_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(1001);
    owned_files.push(("/marks/bulk.bin".to_owned(), vec![0u8; 33 * 1024 * 1024]));
    for i in 0..1000u32 {
        owned_files.push((
            format!("/marks/f{i:04}—caf\u{00E9}….txt"),
            format!("{i}\n").into_bytes(),
        ));
    }
    let file_refs: Vec<(&str, &[u8])> = owned_files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        branch,
        41,
        Some(-10),
        &file_refs,
    );

    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache.clone(),
        apfs_work.clone(),
        true,
    );
    let (guard, mounted) = mount_ws(&svc, branch, 42);
    assert!(
        !mount_fstype(&mounted).contains("(apfs,"),
        "first cold mount must route to NFS"
    );

    let deadline = Instant::now() + Duration::from_secs(8);
    let (prime_mount, holder) = loop {
        let found = fs::read_dir(&apfs_work)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .find_map(|entry| {
                let path = entry.path();
                let name = path.file_name()?.to_str()?;
                if !name.starts_with("prime-mnt-") || !mount_fstype(&path).contains("(apfs,") {
                    return None;
                }
                fs::File::open(&path).ok().map(|file| (path, file))
            });
        if let Some(pair) = found {
            break pair;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for materialize prime mount"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    // Wait until materialize_root applies the root mtime (< 0) right before
    // detach_image, then give unmount(2) time to return EBUSY while held.
    let finish_deadline = Instant::now() + Duration::from_secs(10);
    while fs::symlink_metadata(&prime_mount)
        .map(|m| m.mtime() >= 0)
        .unwrap_or(true)
    {
        assert!(
            Instant::now() < finish_deadline,
            "timed out waiting for materialize_root to finish"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        mount_fstype(&prime_mount).contains("(apfs,"),
        "prime mount must stay mounted while holder fd is open"
    );
    assert!(
        cached_raw_files(&apfs_cache.join("roots")).is_empty(),
        "busy prime mount must not promote an image"
    );

    drop(holder);
    unmount_ws(guard, true);
    drop(svc);

    assert!(
        attached_images_under(&f.host.directory).is_empty(),
        "busy prime detach leaked an attached image"
    );
    assert!(
        mount_fstype(&prime_mount).is_empty(),
        "busy prime detach leaked an APFS mount"
    );
    assert!(
        !prime_mount.exists(),
        "busy prime mount directory remained after service drop"
    );
    f.cleanup();
}
