//! Canonical records and key rotation across the host providers.
use layerfs_home::names::BucketName;
use layerfs_store::backup::bucket::record::{BucketConnect, BucketRecord};

fn request(url: &str) -> BucketConnect {
    BucketConnect {
        name: BucketName::parse("test").unwrap(),
        url: url.into(),
        access_key: "account".into(),
        secret_key: "c2VjcmV0".into(),
    }
}

fn record(url: &str) -> BucketRecord {
    BucketRecord::from_url(&request(url)).unwrap()
}

#[test]
fn all_providers_round_trip_and_build_without_discovery() {
    for (url, provider, other) in [
        (
            "https://Host:443/bucket/path",
            "minio",
            "http://host/bucket/path",
        ),
        (
            "r2://0123456789abcdef0123456789abcdef/bucket/path?jurisdiction=eu",
            "r2",
            "r2://0123456789abcdef0123456789abcdef/bucket/path",
        ),
        (
            "s3://bucket/path?region=eu-west-1&endpoint=https://Host:443",
            "s3",
            "s3://bucket/path?region=us-east-1&endpoint=https://host",
        ),
        ("s3://bucket", "s3", "s3://bucket?endpoint=https://other"),
        ("gs://bucket/path", "gcs", "gs://bucket/other"),
        (
            "azblob://account/container/path",
            "azblob",
            "azblob://other/container/path",
        ),
    ] {
        let current = record(url);
        assert_eq!(current.to_record().get_text("provider"), Some(provider));
        assert_eq!(current.url(), url);
        assert!(current.same_place(&record(&current.url()).with_access_key("rotated")));
        assert!(!current.same_place(&record(other)));
        assert!(!format!("{current:?}").contains("c2VjcmV0"));
        current
            .driver_with(request(url).credentials())
            .unwrap_or_else(|e| panic!("{url}: {e:?}"));
    }
    assert!(
        record("s3://bucket/path/?endpoint=https://Host:443&region=us-east-1")
            .same_place(&record("s3://bucket/path?endpoint=https://host"))
    );
}

#[test]
fn cloud_records_reject_ambiguous_parameters_and_embedded_credentials() {
    for url in [
        "s3://bucket?region=a&region=b",
        "s3://bucket?endpoint=http://u:p@host",
        "s3://bucket?endpoint=https://host/path",
        "gs://bucket?token=x",
        "gs://bucket/../outside",
        "azblob://invalid.account/container",
        "azblob://account/no_caps",
        "azblob://account",
    ] {
        assert!(BucketRecord::from_url(&request(url)).is_err(), "{url}");
    }
}
