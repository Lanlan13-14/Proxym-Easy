use std::fmt;

/// Failures while configuring, detecting, decoding, or swapping a rule source.
///
/// These stay inside the rule-source module. Callers that want a single
/// `Box<dyn Error>` can use [`RuleSourceError`]'s `Display`/`Error` impls.
#[derive(Debug)]
pub enum RuleSourceError {
    /// The URL is empty or not `http`/`https`.
    InvalidUrl(String),
    /// A numeric or path setting is outside the accepted range.
    InvalidConfig(String),
    /// The bytes are shorter than the format's fixed prefix.
    Truncated {
        format: &'static str,
        have: usize,
        need: usize,
    },
    /// The leading magic bytes are not the format being decoded.
    WrongMagic {
        expected: &'static str,
        found: Vec<u8>,
    },
    /// Magic identifies one format but the caller required the other.
    MismatchedFormat {
        expected: RuleFormatKind,
        found: RuleFormatKind,
    },
    /// The container opened, but a length, version, or item is not valid.
    Malformed {
        format: &'static str,
        detail: String,
    },
    /// A decoded structure uses a version this subset does not implement.
    Unsupported {
        format: &'static str,
        detail: String,
    },
    /// Cache metadata or the on-disk swap failed a deterministic check.
    Cache(String),
}

/// Which binary container a blob claims to be, after magic detection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum RuleFormatKind {
    /// Mihomo MRS: `MRS\x01` followed by a Zstandard frame.
    Mrs,
    /// sing-box SRS: `SRS`, a version byte, then a zlib member.
    Srs,
}

impl RuleFormatKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mrs => "mrs",
            Self::Srs => "srs",
        }
    }
}

impl fmt::Display for RuleFormatKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl fmt::Display for RuleSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(detail) => write!(f, "invalid rule-source url: {detail}"),
            Self::InvalidConfig(detail) => write!(f, "invalid rule-source config: {detail}"),
            Self::Truncated { format, have, need } => {
                write!(
                    f,
                    "{format} truncated: have {have} bytes, need at least {need}"
                )
            }
            Self::WrongMagic { expected, found } => {
                write!(f, "{expected} wrong magic: {found:02x?}")
            }
            Self::MismatchedFormat { expected, found } => {
                write!(
                    f,
                    "rule-source format mismatch: expected {expected}, found {found}"
                )
            }
            Self::Malformed { format, detail } => write!(f, "{format} malformed: {detail}"),
            Self::Unsupported { format, detail } => write!(f, "{format} unsupported: {detail}"),
            Self::Cache(detail) => write!(f, "rule-source cache: {detail}"),
        }
    }
}

impl std::error::Error for RuleSourceError {}

pub type RuleSourceResult<T> = Result<T, RuleSourceError>;
