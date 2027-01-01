//! Validation shared by reads and changes.
use crate::lookup as args;
use layerfs_protocol::sdk::SdkRefusal;

pub fn path(value: &str) -> Result<String, SdkRefusal> {
    if value.len() > 4096
        || value.as_bytes().contains(&0)
        || !(value == "/"
            || (value.starts_with('/')
                && !value.ends_with('/')
                && value[1..]
                    .split('/')
                    .all(|s| !s.is_empty() && s != "." && s != "..")))
    {
        return Err(args::invalid(
            "expected an absolute path without empty, dot or parent components",
        ));
    }
    Ok(value.to_owned())
}
