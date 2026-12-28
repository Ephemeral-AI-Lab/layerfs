//! Validation shared by reads and changes.
use crate::lookup as args;
use layerfs_content::filesystem::limits::{MAXIMUM_PATH_BYTES, MAXIMUM_PATH_COMPONENTS};
use layerfs_protocol::sdk::SdkRefusal;

/// The length refusal a path over [`MAXIMUM_PATH_BYTES`] gets (#1683): it
/// names the limit, where the grammar refusal below never mentioned length.
pub fn path_too_long(value: &str) -> SdkRefusal {
    args::invalid(format!(
        "path is {} bytes; a path is at most {MAXIMUM_PATH_BYTES} bytes",
        value.len()
    ))
}

pub fn path(value: &str) -> Result<String, SdkRefusal> {
    if value.len() > MAXIMUM_PATH_BYTES {
        return Err(path_too_long(value));
    }
    // The component bound the content layer's own validator enforces, checked
    // here so a call is refused for the count and its message names it
    // (#1683). A rooted path's leading separator contributes no component, so
    // the count is the separators after it, plus one.
    let components = if value == "/" {
        0
    } else {
        value.matches('/').count() + 1
    };
    if components > MAXIMUM_PATH_COMPONENTS {
        return Err(args::invalid(format!(
            "path has {components} components; a path has at most {MAXIMUM_PATH_COMPONENTS} components"
        )));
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
