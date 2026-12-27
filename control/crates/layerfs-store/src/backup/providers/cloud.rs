//! Additional cloud URLs. Credentials never come from the URL.
use crate::backup::bucket::record::{remote_error, BucketConnect};
use crate::backup::bucket::registry::bucket_path;
use crate::backup::bucket::{driver::check_name, RemoteError};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

pub(crate) fn validate_region(region: &str) -> Result<(), RemoteError> {
    if region.is_empty()
        || !region
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(RemoteError::Invalid("invalid S3 region".into()));
    }
    Ok(())
}

pub(crate) fn validate_endpoint(endpoint: &str) -> Result<(), RemoteError> {
    let invalid =
        || RemoteError::Invalid("expected an HTTP(S) endpoint without credentials or path".into());
    let authority = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .ok_or_else(invalid)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    let (host, port) = if let Some(ip) = authority.strip_prefix('[') {
        let (ip, rest) = ip.split_once(']').ok_or_else(invalid)?;
        ip.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
        (
            ip,
            if rest.is_empty() {
                None
            } else {
                Some(rest.strip_prefix(':').ok_or_else(invalid)?)
            },
        )
    } else {
        let (host, port) = authority
            .split_once(':')
            .map_or((authority, None), |(h, p)| (h, Some(p)));
        if !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(invalid());
        }
        (host, port)
    };
    if host.is_empty() || port.is_some_and(|p| p.parse::<u16>().unwrap_or(0) == 0) {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) fn validate_bucket(bucket: &str, provider: &str) -> Result<(), RemoteError> {
    let bytes = bucket.as_bytes();
    if !(3..=63).contains(&bytes.len())
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
        || !bytes.iter().all(|&b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || b == b'-'
                || (provider != "azblob" && b == b'.')
                || (provider == "gcs" && b == b'_')
        })
        || (provider == "azblob" && bucket.contains("--"))
    {
        return Err(RemoteError::Invalid(match provider {
            "s3" => format!("S3 bucket name {bucket:?} is not valid: 3 to 63 lowercase letters, digits, dots and hyphens, starting and ending with a letter or digit"),
            "gcs" => "invalid GCS bucket name".into(),
            _ => "invalid Azure container name".into(),
        }));
    }
    Ok(())
}

pub(crate) fn validate_account(account: &str) -> Result<(), RemoteError> {
    if !(3..=24).contains(&account.len())
        || !account
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(RemoteError::Invalid("invalid Azure storage account".into()));
    }
    Ok(())
}

pub(crate) fn record(
    request: &BucketConnect,
    provider: &str,
    rest: &str,
) -> Result<SdkValue, SdkRefusal> {
    let bad = || refused("InvalidInput", "invalid cloud bucket URL or query");
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (account, path) = if provider == "azblob" {
        let (account, path) = path.split_once('/').ok_or_else(bad)?;
        validate_account(account).map_err(remote_error)?;
        (account, path)
    } else {
        ("", path)
    };
    if path.starts_with('/') {
        return Err(bad());
    }
    let (bucket, prefix) = bucket_path(path)?;
    validate_bucket(&bucket, provider).map_err(remote_error)?;
    if !prefix.is_empty() {
        check_name(&prefix).map_err(remote_error)?;
    }
    let mut fields = vec![
        ("name", SdkValue::text(request.name.as_str())),
        ("provider", SdkValue::text(provider)),
        ("bucket", SdkValue::text(bucket)),
        ("prefix", SdkValue::text(prefix)),
        ("access_key", SdkValue::text(&request.access_key)),
    ];
    if provider == "s3" {
        let (mut region, mut endpoint) = (None, None);
        if !query.is_empty() {
            for pair in query.split('&') {
                match pair.split_once('=') {
                    Some(("region", value)) if region.is_none() => {
                        validate_region(value).map_err(remote_error)?;
                        region = Some(value);
                    }
                    Some(("endpoint", value)) if endpoint.is_none() => {
                        validate_endpoint(value).map_err(remote_error)?;
                        endpoint = Some(value.trim_end_matches('/'));
                    }
                    _ => return Err(bad()),
                }
            }
        }
        fields.push(("region", SdkValue::text(region.unwrap_or("us-east-1"))));
        if let Some(endpoint) = endpoint {
            fields.push(("endpoint", SdkValue::text(endpoint)));
        }
    } else if rest.contains('?') {
        return Err(bad());
    } else if provider == "azblob" {
        fields.push(("account", SdkValue::text(account)));
    }
    Ok(SdkValue::Map(
        fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
    ))
}
