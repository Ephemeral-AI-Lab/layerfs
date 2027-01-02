//! Validation shared by reads and changes.
use crate::lookup as args;
use layerfs_content::filesystem::limits::MAXIMUM_PATH_BYTES;
use layerfs_protocol::sdk::SdkRefusal;

pub fn path(value: &str) -> Result<String, SdkRefusal> {
    if value.len() > MAXIMUM_PATH_BYTES {
        return Err(too_long(value.len()));
    }
    if value.as_bytes().contains(&0)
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

pub(crate) fn too_long(bytes: usize) -> SdkRefusal {
    args::invalid(format!(
        "path is {bytes} bytes, over the {MAXIMUM_PATH_BYTES}-byte path length limit"
    ))
}

pub(crate) fn too_long_below(to: &str, bytes: usize) -> SdkRefusal {
    args::invalid(format!(
        "a path below {to} would be {bytes} bytes, over the {MAXIMUM_PATH_BYTES}-byte path length limit"
    ))
}
