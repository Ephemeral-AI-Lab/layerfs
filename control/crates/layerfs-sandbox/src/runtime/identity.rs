//! Validated full Engine IDs; never a prefix, name, PID or guessed path.
use super::RuntimeError;
use std::fmt;
/// Exact acknowledged container identity, never a name/prefix selector.
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub struct ContainerId([u8; 64]);
impl ContainerId {
    /// Validates a full acknowledged Engine identity.
    pub fn parse(value: &str) -> Result<Self, RuntimeError> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || value.bytes().all(|c| c == b'0')
        {
            return Err(RuntimeError::Protocol("full Engine identity"));
        }
        let mut bytes = [0; 64];
        bytes.copy_from_slice(value.as_bytes());
        Ok(Self(bytes))
    }
    /// Exact Engine path component.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated ASCII identity")
    }
    /// A fresh random identity in the Engine's form (64 lowercase hex, not
    /// all zero), so records, names and the cgroup directory treat a local
    /// Sandbox like a container.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn random() -> Result<Self, RuntimeError> {
        let mut bytes = [0u8; 32];
        layerfs_os::random::fill(&mut bytes)?;
        let text = layerfs_protocol::sdk::hex(&bytes);
        Self::parse(&text)
    }
}
impl fmt::Debug for ContainerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ContainerId").field(&self.as_str()).finish()
    }
}
impl fmt::Display for ContainerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
