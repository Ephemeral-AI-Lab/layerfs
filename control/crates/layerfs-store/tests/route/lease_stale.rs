//! Stale Store leases (H §7.8, O35) through the public lease calls: a
//! read reports a stale lease and changes nothing; `holders` removes and
//! logs it once, keeps the live holders' leases, and a lease already gone
//! is no failure. Replaces the inline `remove_stale` test that sat in
//! product source.
use layerfs_home::disk::paths;
use layerfs_store::admin::open::lease::{holders, read_holders};

/// Above `i32::MAX`: names no single process, so never alive.
const GONE: u32 = i32::MAX as u32 + 1;
/// Always present (`kill` answers it, or refuses it with EPERM).
const LIVE: u32 = 1;

struct Root(std::path::PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_stale_lease_is_removed_once_and_a_live_one_kept() {
    let root = Root(std::env::temp_dir().join(format!("layerfs-lease-{}", std::process::id())));
    let home = root.0.as_path();
    let dir = paths::lease_dir(home, "s");
    std::fs::create_dir_all(&dir).unwrap();
    let stale = dir.join(GONE.to_string());
    let live = dir.join(LIVE.to_string());
    std::fs::write(&stale, "1\n").unwrap();
    std::fs::write(&live, "1\n").unwrap();
    let log = paths::log_dir(home).join("leases.jsonl");

    // a read reports both and removes nothing
    assert_eq!(read_holders(home, "s").unwrap(), (vec![LIVE], vec![GONE]));
    assert!(stale.exists() && !log.exists());

    // the first use removes the stale lease and logs it; the live one stays
    assert_eq!(holders(home, "s").unwrap(), vec![LIVE]);
    assert!(!stale.exists() && live.exists());
    let logged = std::fs::read_to_string(&log).unwrap();
    assert_eq!(logged.lines().count(), 1, "{logged}");
    assert!(logged.contains("removed_stale_lease_of"), "{logged}");

    // with the stale lease gone, a second use is no failure and logs nothing
    assert_eq!(holders(home, "s").unwrap(), vec![LIVE]);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), logged);
}

#[test]
fn a_bootless_lease_with_another_start_time_is_stale() {
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let child = Child(
        std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("/bin/sleep starts"),
    );
    let reused_pid = child.0.id();
    let observed = layerfs_os::process::LocalProcess::observe(reused_pid).unwrap();
    let other_start = if observed.start <= 1 {
        2
    } else {
        observed.start - 1
    };

    let root =
        Root(std::env::temp_dir().join(format!("layerfs-lease-bootless-{}", std::process::id())));
    let home = root.0.as_path();
    let dir = paths::lease_dir(home, "s");
    std::fs::create_dir_all(&dir).unwrap();
    let matching = dir.join(reused_pid.to_string());
    std::fs::write(&matching, format!("1 {}\n", observed.start)).unwrap();
    assert_eq!(read_holders(home, "s").unwrap(), (vec![reused_pid], vec![]));

    // A zero start records an unknown observation, not a different process.
    std::fs::write(&matching, "1 0\n").unwrap();
    assert_eq!(holders(home, "s").unwrap(), vec![reused_pid]);
    assert!(matching.exists());

    std::fs::write(&matching, format!("1 {other_start}\n")).unwrap();
    assert_eq!(read_holders(home, "s").unwrap(), (vec![], vec![reused_pid]));
    assert_eq!(holders(home, "s").unwrap(), Vec::<u32>::new());
    assert!(!matching.exists());
}
