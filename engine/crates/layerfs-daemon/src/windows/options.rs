//! Native WinFsp presentation and recovery options.
use super::Result;
#[derive(Clone, Copy, Debug, Default)]
pub struct MountOptions {
    pub fold: bool,
    pub network: bool,
    /// An opt-in for this process only. Recovery never arms a new timer.
    pub auto_checkpoint: Option<std::num::NonZeroU32>,
}

impl MountOptions {
    pub fn tag(self) -> &'static str {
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

    pub fn validate(self, point: &str) -> Result<()> {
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

/// The CLI and daemon must agree on whether to import pending rows.
/// Committed recovery holds the same lease but never reads the old overlay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Origin<'a> {
    Fresh,
    Checkpoint(&'a str),
    Pending(&'a str),
    Committed { tag: &'a str, nonce: &'a str },
}
impl<'a> Origin<'a> {
    pub fn replaces(self) -> bool {
        matches!(self, Self::Pending(_) | Self::Committed { .. })
    }

    fn arguments(self, options: MountOptions) -> Result<Vec<String>> {
        let mut out = Vec::new();
        if let Some(interval) = options.auto_checkpoint {
            if self != Self::Fresh {
                return Err("automatic checkpoints require a fresh mount".into());
            }
            out.extend(["--auto-checkpoint".into(), interval.to_string()]);
        }
        match self {
            Self::Fresh => (),
            Self::Checkpoint(token) => out.extend(["--checkpoint".into(), token.into()]),
            Self::Pending(nonce) => out.extend(["--pending".into(), nonce.into()]),
            Self::Committed { tag, nonce } => {
                out.extend(["--committed".into(), tag.into(), nonce.into()])
            }
        }
        Ok(out)
    }

    fn parse(tail: &'a [String], options: &mut MountOptions) -> Result<Self> {
        match tail {
            [] => Ok(Self::Fresh),
            [flag, seconds] if flag == "--auto-checkpoint" => {
                options.auto_checkpoint =
                    Some(seconds.parse().map_err(|_| "invalid checkpoint interval")?);
                Ok(Self::Fresh)
            }
            [flag, id] if flag == "--checkpoint" => Ok(Self::Checkpoint(id)),
            [flag, nonce] if flag == "--pending" => Ok(Self::Pending(nonce)),
            [flag, tag, nonce]
                if flag == "--committed"
                    && (tag == options.tag() || (tag == "v2" && options.tag() == "v3")) =>
            {
                Ok(Self::Committed { tag, nonce })
            }
            _ => Err("invalid WinFsp launch options".into()),
        }
    }
}

/// The public portion of a mount launch. No authority or login lives here.
#[derive(Clone, Copy)]
pub struct Mount<'a> {
    pub id: &'a str,
    pub branch: &'a str,
    pub name: &'a str,
    pub path: &'a str,
    pub options: MountOptions,
    pub origin: Origin<'a>,
}

impl<'a> Mount<'a> {
    fn validate(&self) -> Result<()> {
        super::local::component(self.name)?;
        super::local::component(self.branch)?;
        super::local::project(self.id)?;
        self.options.validate(self.path)
    }
    pub fn arguments(&self, dir: &str) -> Result<Vec<String>> {
        self.validate()?;
        let mut args = vec![
            super::START.to_owned(),
            dir.into(),
            self.options.tag().into(),
            self.id.into(),
            self.branch.into(),
            self.name.into(),
            self.path.into(),
        ];
        args.extend(self.origin.arguments(self.options)?);
        Ok(args)
    }
    pub fn parse(args: &'a [String]) -> Result<(&'a str, Self)> {
        let [start, dir, tag, id, branch, name, path, tail @ ..] = args else {
            return Err("expected private Windows daemon launch".into());
        };
        if start != super::START {
            return Err("unsupported Windows daemon protocol".into());
        }
        let mut options = MountOptions::from_tag(tag).ok_or("invalid WinFsp mode")?;
        let origin = Origin::parse(tail, &mut options)?;
        let request = Self {
            id,
            branch,
            name,
            path,
            options,
            origin,
        };
        request.validate()?;
        Ok((dir, request))
    }
}
