//! The portable subset of relative Windows symlink targets.
use std::io;

/// Validate on both import and readback. Disallow parent traversal even
/// after rename, device names, rooted paths, UNC, alternate streams and
/// Win32 normalization aliases. A terminal slash denotes a directory.
pub fn relative(target: &str, directory: bool) -> io::Result<String> {
    let invalid = || io::Error::other("expected a relative link inside the Workspace");
    let path = target.replace('\\', "/");
    let mut components = Vec::new();
    for part in path.strip_suffix('/').unwrap_or(&path).split('/') {
        if part == "." {
            continue;
        }
        if part.is_empty()
            || part.ends_with([' ', '.'])
            || part.chars().any(|c| c < ' ' || r#":*?"<>|"#.contains(c))
        {
            return Err(invalid());
        }
        let base = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        if matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|p| {
            base.strip_prefix(p)
                .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s))
        }) {
            return Err(invalid());
        }
        components.push(part);
    }
    if components.is_empty() {
        return Err(invalid());
    }
    let mut result = components.join("/");
    if directory || path.ends_with('/') {
        result.push('/')
    }
    Ok(result)
}
