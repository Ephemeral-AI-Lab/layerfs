use layerfs_home::names::{
    legacy_prefix, matches_provider_name, provider_prefix, provider_prefix_hex,
};

#[test]
fn provider_prefix_uses_sixteen_hex_not_eight() {
    let a = "0123456789abcdef0123456789abcdef";
    let b = "01234567fedcba980123456789abcdef";
    assert_eq!(provider_prefix(a), "layerfs-0123456789abcdef-");
    assert_eq!(legacy_prefix(a), "layerfs-01234567-");
    assert_ne!(provider_prefix(a), provider_prefix(b));
    // the earlier 8-hex names collided for these two homes
    assert_eq!(legacy_prefix(a), legacy_prefix(b));
}

#[test]
fn a_short_home_id_does_not_panic() {
    assert_eq!(provider_prefix("abc"), "layerfs-abc-");
    assert_eq!(legacy_prefix("abc"), "layerfs-abc-");
}

#[test]
fn matches_provider_name_accepts_the_three_eras() {
    let id = "0123456789abcdef0123456789abcdef";
    assert!(matches_provider_name(id, "layerfs-0123456789abcdef-docker"));
    assert!(matches_provider_name(id, "layerfs-01234567-docker"));
    assert!(matches_provider_name(id, "lfs-01234567-live"));
    assert!(!matches_provider_name(
        id,
        "layerfs-fedcba9876543210-docker"
    ));
    assert!(!matches_provider_name(id, "layerfs-fedcba98-docker"));
    assert!(!matches_provider_name(id, "lfs-fedcba98-live"));
    assert!(!matches_provider_name(id, "docker"));
    assert!(!matches_provider_name(id, "layerfs-01234567"));
}

#[test]
fn matches_provider_name_pins_only_32_bits_for_eight_hex_names() {
    let home = "0123456789abcdef0123456789abcdef";
    let collides = "01234567fedcba980123456789abcdef";
    assert!(matches_provider_name(home, "layerfs-01234567-live"));
    assert!(matches_provider_name(collides, "layerfs-01234567-live"));
    assert!(matches_provider_name(collides, "lfs-01234567-live"));
    assert!(!matches_provider_name(
        collides,
        "layerfs-0123456789abcdef-live"
    ));
}

#[test]
fn provider_prefix_hex_reads_the_three_eras_and_nothing_else() {
    assert_eq!(
        provider_prefix_hex("layerfs-0123456789abcdef-docker"),
        Some("0123456789abcdef")
    );
    assert_eq!(
        provider_prefix_hex("layerfs-01234567-docker"),
        Some("01234567")
    );
    assert_eq!(provider_prefix_hex("lfs-01234567-live"), Some("01234567"));
    // the 16-hex form is the longest, and a name needs its tail after a `-`
    assert_eq!(provider_prefix_hex("layerfs-0123456789abcdef"), None);
    assert_eq!(provider_prefix_hex("layerfs-01234567"), None);
    assert_eq!(
        provider_prefix_hex("layerfs-fedcba9876543210-live"),
        Some("fedcba9876543210")
    );
    assert_eq!(provider_prefix_hex("docker"), None);
    assert_eq!(provider_prefix_hex("layerfs-nothex-docker"), None);
    assert_eq!(provider_prefix_hex("lfs-0123456-live"), None);
}
