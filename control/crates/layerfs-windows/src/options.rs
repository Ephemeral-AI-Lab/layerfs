//! Native WinFsp presentation and recovery options.
use crate::Result;
#[derive(Clone, Copy, Debug, Default)]
pub struct MountOptions {
    pub fold: bool,
    pub network: bool,
    /// An opt-in for this process only. Recovery never arms a new timer.
    pub auto_checkpoint: Option<std::num::NonZeroU32>,
}

impl MountOptions {
    pub(crate) fn tag(self) -> &'static str {
        match (self.network, self.fold) {
            (false, false) => "v3",
            (false, true) => "v3i",
            (true, false) => "v3n",
            (true, true) => "v3ni",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        let (network, fold) = match tag {
            "v3" => (false, false),
            "v3i" => (false, true),
            "v3n" => (true, false),
            "v3ni" => (true, true),
            _ => return None,
        };
        Some(Self {
            network,
            fold,
            auto_checkpoint: None,
        })
    }

    pub(crate) fn validate(self, point: &str) -> Result<()> {
        if self.network
            && !(point.len() == 2
                && point.as_bytes()[0].is_ascii_alphabetic()
                && point.ends_with(':'))
        {
            return Err("network volume requires a drive letter".into());
        }
        Ok(())
    }
}
