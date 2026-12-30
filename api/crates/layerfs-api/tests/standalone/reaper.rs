//! The Store connection reaper stays under #535 D11 (manual machine
//! lifecycle): it frees an open Store this process no longer uses. No real
//! waiting: the reaper's own pass is run with a chosen idle period.
// Requires the Unix host worker and Store lease management.
#![cfg(unix)]
#[path = "../support/root.rs"]
mod root;
#[path = "../../../../../control/crates/layerfs-machine/tests/support/thread_limit.rs"]
mod thread_limit;
use layerfs_api::home::{self};
use layerfs_home::disk::paths;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::open::{close, host, lease};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-reaper-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn call(home: &Path, name: &str, args: &[(&str, &str)]) -> Result<SdkValue, SdkRefusal> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), SdkValue::text(*v)))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
}

fn ok(home: &Path, name: &str, args: &[(&str, &str)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|r| panic!("{name}: {r:?}"))
}

#[test]
fn the_reaper_closes_an_unused_store() {
    let home = tempdir("home");
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "hello\n").unwrap();
    home::open(&home).unwrap();
    ok(&home, "store.create", &[("name", "shop")]);
    let folder_text = folder.display().to_string();
    ok(
        &home,
        "project.init",
        &[("project", "shop/api"), ("folder", &folder_text)],
    );
    ok(&home, "branch.list", &[("project", "shop/api")]);
    // the calls left the Store open in this process: a pass with a long
    // period keeps it (it was just used)
    assert_eq!(
        layerfs_store::admin::with_users::close_idle(Duration::from_secs(3600)),
        0
    );
    // the reaper's pass once it is unused past its period closes it, and
    // nothing is left open after
    assert!(layerfs_store::admin::with_users::close_idle(Duration::ZERO) >= 1);
    assert_eq!(
        layerfs_store::admin::with_users::close_idle(Duration::ZERO),
        0
    );
    assert_eq!(lease::holders(&home, "shop").unwrap(), Vec::<u32>::new());
    std::fs::remove_dir_all(&home).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A private home holding Store `shop` with project `shop/api`, Inited from
/// a README, and the folder it came from. This process holds nothing of the
/// Store afterwards.
fn shop(tag: &str) -> (PathBuf, PathBuf) {
    let home = tempdir(tag);
    let folder = tempdir(&format!("{tag}-folder"));
    std::fs::write(folder.join("README.md"), "hello\n").unwrap();
    home::open(&home).unwrap();
    ok(&home, "store.create", &[("name", "shop")]);
    let folder_text = folder.display().to_string();
    ok(
        &home,
        "project.init",
        &[("project", "shop/api"), ("folder", &folder_text)],
    );
    layerfs_store::admin::with_users::close_idle(Duration::ZERO);
    (home, folder)
}

fn close_idle() -> usize {
    layerfs_store::admin::with_users::close_idle(Duration::ZERO)
}

/// The lease file that would name this process.
fn lease_file(home: &Path) -> PathBuf {
    paths::lease_dir(home, "shop").join(std::process::id().to_string())
}

/// What the lease folder says of Store `shop`: whether this process holds
/// its lease, and how many other live holders it names.
fn leases(home: &Path) -> String {
    format!(
        "held={} lease={} others={}",
        lease::held_here(home, "shop"),
        lease_file(home).is_file(),
        lease::holders(home, "shop").unwrap().len()
    )
}

/// A refusal as `code: message`; an answer as `answered`.
fn said<T>(outcome: Result<T, SdkRefusal>) -> String {
    match outcome {
        Ok(_) => "answered".to_owned(),
        Err(refusal) => format!("{}: {}", refusal.code, refusal.message),
    }
}

fn not_run(home: &Path, folder: &Path) {
    eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(folder);
}

/// In the copy of the open case: the read refused under the limit and what
/// the process holds of the Store then; the same once the limit is gone.
fn open_copy() {
    let copy = thread_limit::Copy;
    let home = copy.arg();
    let read = || call(&home, "branch.list", &[("project", "shop/api")]);
    copy.ready();
    let refused = said(read());
    let closed = close::close_report(&paths::store_file(&home, "shop"))
        .unwrap()
        .closed;
    copy.limited(format!(
        "{refused} | {} closed={closed} idle={} hosts={}",
        leases(&home),
        close_idle(),
        host::host_store_count(&home)
    ));
    let branches = match read() {
        Ok(page) => match page.get("items") {
            Some(SdkValue::List(rows)) => rows.len().to_string(),
            _ => "no items".to_owned(),
        },
        Err(refusal) => format!("{}: {}", refusal.code, refusal.message),
    };
    let held = leases(&home);
    let idle = close_idle();
    let again = close_idle();
    copy.restored(format!(
        "branches={branches} | {held} idle={idle} again={again}; {}",
        leases(&home)
    ));
}

/// In the copy of the host case: the host route's open refused under the
/// limit before it claims a lease; the same once the limit is gone.
fn host_copy() {
    let copy = thread_limit::Copy;
    let home = copy.arg();
    let stats = || host::run_host(&home, "shop", "unused", "store.stats", SdkValue::map([]));
    copy.ready();
    let refused = said(stats());
    copy.limited(format!(
        "{refused} | {} idle={} hosts={}",
        leases(&home),
        close_idle(),
        host::host_store_count(&home)
    ));
    let stats = said(stats());
    let held = leases(&home);
    let role = std::fs::read_to_string(lease_file(&home))
        .map(|text| text.split_whitespace().last().unwrap_or("none").to_owned())
        .unwrap_or_else(|_| "none".to_owned());
    let hosts = host::host_store_count(&home);
    let closed = close::close_report(&paths::store_file(&home, "shop"))
        .unwrap()
        .closed;
    copy.restored(format!(
        "stats={stats} | {held} role={role} hosts={hosts}; closed={closed} hosts={} {}",
        host::host_store_count(&home),
        leases(&home)
    ));
}

/// A reaper thread the OS refused to start is the open's refusal
/// (layerfs-project#213): nothing is held of the Store, and the next open
/// works. The copy starts cold: this process's reaper runs already.
#[test]
fn thread_limit_an_open_whose_reaper_did_not_start_is_refused_with_nothing_held() {
    if thread_limit::copy("reaper-open").is_some() {
        return open_copy();
    }
    let (home, folder) = shop("limit-open");
    let Some(mut parent) = thread_limit::Parent::start(
        "reaper-open",
        "thread_limit_an_open_whose_reaper_did_not_start_is_refused_with_nothing_held",
        &home,
    ) else {
        return not_run(&home, &folder);
    };
    parent.deny();
    let line = parent.limited();
    let (refusal, held) = line.split_once(" | ").unwrap_or_else(|| panic!("{line}"));
    assert!(
        refusal.starts_with("Unavailable: could not start the Store reaper")
            && refusal.contains("os error 11"),
        "{line}"
    );
    assert_eq!(
        held, "held=false lease=false others=0 closed=false idle=0 hosts=0",
        "{line}"
    );
    let line = parent.restored();
    assert_eq!(
        line,
        "branches=1 | held=true lease=true others=0 idle=1 again=0; \
         held=false lease=false others=0"
    );
    parent.finish();
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(folder);
}

/// The host route takes its lease only once the reaper runs
/// (layerfs-project#213): refused under the limit, it claims none.
#[test]
fn thread_limit_a_host_open_whose_reaper_did_not_start_claims_no_lease() {
    if thread_limit::copy("reaper-host").is_some() {
        return host_copy();
    }
    let (home, folder) = shop("limit-host");
    let Some(mut parent) = thread_limit::Parent::start(
        "reaper-host",
        "thread_limit_a_host_open_whose_reaper_did_not_start_claims_no_lease",
        &home,
    ) else {
        return not_run(&home, &folder);
    };
    parent.deny();
    let line = parent.limited();
    let (refusal, held) = line.split_once(" | ").unwrap_or_else(|| panic!("{line}"));
    assert!(
        refusal.starts_with("Unavailable: could not start the Store reaper")
            && refusal.contains("os error 11"),
        "{line}"
    );
    assert_eq!(
        held, "held=false lease=false others=0 idle=0 hosts=0",
        "{line}"
    );
    let line = parent.restored();
    assert_eq!(
        line,
        "stats=answered | held=true lease=true others=0 role=host-worker hosts=1; \
         closed=true hosts=0 held=false lease=false others=0"
    );
    parent.finish();
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(folder);
}
