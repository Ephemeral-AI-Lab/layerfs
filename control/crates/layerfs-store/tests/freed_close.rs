//! A Store closed unused notes the memory it freed (#1458), so a machine's
//! worker trims after it; the reaper's passes that close nothing note
//! nothing, so an idle worker stays asleep. The notes are the process's, so
//! this is the binary's one test.
use layerfs_home::disk::{self, paths};
use layerfs_store::admin::heap::FREED;
use layerfs_store::admin::open::close::close_idle;
use layerfs_store::admin::open::{args::OpenArgs, cache, lease};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static TRIMS: AtomicUsize = AtomicUsize::new(0);
const STILL: Duration = Duration::from_millis(200);

#[test]
fn only_a_pass_that_closed_a_store_notes_freed_memory() {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("layerfs-freed-close-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    disk::open(&home).unwrap();
    match layerfs_store::backend::sqlite::create::create(&home, "shop", None) {
        Ok(_) => {}
        Err(refusal) if refusal.message.contains("does not carry SQLite locks") => {
            eprintln!("NOT_RUN: this filesystem cannot hold a Store: {refusal:?}");
            return;
        }
        Err(refusal) => panic!("store.create: {refusal:?}"),
    }
    close_idle(Duration::ZERO);
    std::thread::spawn(|| {
        layerfs_os::process::trim_after_quiet(&FREED, STILL, Duration::from_secs(60), || {
            TRIMS.fetch_add(1, Ordering::SeqCst);
            true
        })
    });
    let args = OpenArgs {
        home: Some(home.clone()),
        store: Some("shop".to_owned()),
        store_path: Some(paths::store_file(&home, "shop").display().to_string()),
        ..OpenArgs::default()
    };
    cache::hold(&args, Some(lease::hold(&home, "shop").unwrap())).unwrap();
    // passes that find nothing unused, longer than the quiet wait
    for _ in 0..5 {
        assert_eq!(close_idle(Duration::from_secs(3600)), 0);
        std::thread::sleep(STILL / 2);
    }
    std::thread::sleep(STILL * 2);
    assert_eq!(TRIMS.load(Ordering::SeqCst), 0, "an empty pass was noted");
    assert_eq!(close_idle(Duration::ZERO), 1);
    let until = Instant::now() + Duration::from_secs(10);
    while TRIMS.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < until, "the close was not noted");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::remove_dir_all(&home).unwrap();
}
