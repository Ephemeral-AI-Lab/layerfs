//! Proves `lease::share_claimed` follows live claimed leases across `share()`
//! clones, returns `None` once the final handle drops, and never shares an
//! exclusive lease.
use layerfs_home::disk::{self, paths};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::open::lease;

#[test]
fn share_claimed_follows_live_claimed_leases_and_never_shares_exclusive() {
    let home = std::env::temp_dir().join(format!("lfs-share-claimed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let store = "shared_test";
    disk::private_dir(&paths::store_dir(&home, store)).unwrap();
    disk::write_record(
        &paths::store_record(&home, store),
        &SdkValue::map([
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text("docker")),
            ("path", SdkValue::text("/tmp/unused.sqlite")),
        ]),
    )
    .unwrap();

    assert!(lease::share_claimed(&home, store).is_none());

    let (claimed, _) = lease::claim(&home, store).unwrap();
    let shared = lease::share_claimed(&home, store).expect("shares live claimed lease");
    let shared_again = claimed.share();
    drop(claimed);
    assert!(
        lease::share_claimed(&home, store).is_some(),
        "shared claimed lease keeps share_claimed alive"
    );
    drop(shared);
    drop(shared_again);
    assert!(
        lease::share_claimed(&home, store).is_none(),
        "dropping final claimed lease ends share_claimed"
    );

    let excl = lease::hold_exclusive_locked(&home, store).unwrap();
    assert!(
        lease::share_claimed(&home, store).is_none(),
        "exclusive lease must never be shared"
    );
    drop(excl);
    let _ = std::fs::remove_dir_all(&home);
}
