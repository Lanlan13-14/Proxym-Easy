use std::time::Duration;

use url::Url;

use serde::{Deserialize, Serialize};

use crate::rule_sources::error::{RuleFormatKind, RuleSourceError, RuleSourceResult};

/// How a remote rule source is fetched and which binary container it must be.
///
/// This is the Nuvex-native configuration model. It is deliberately not a
/// Mihomo `rule-providers` document and not a sing-box `rule_set` document:
/// one struct covers both formats, and `format` says which decoder is allowed
/// to accept the body. Detection still rejects a body whose magic disagrees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSourceConfig {
    /// Stable name used in cache paths and replacement generations.
    pub name: String,
    /// Remote `http` or `https` URL. Downloads are not performed by this type.
    pub url: String,
    /// Container the body must decode as. `None` accepts whichever magic matches.
    #[serde(default)]
    pub format: Option<ConfiguredFormat>,
    /// How often a successful body may be refreshed. `0` means manual only.
    #[serde(default = "default_interval")]
    pub interval_seconds: u64,
    /// Refuse a downloaded body larger than this many bytes before decoding.
    #[serde(default = "default_size_limit")]
    pub size_limit_bytes: u64,
    /// Directory that owns `<name>.bin` and `<name>.meta`.
    pub cache_dir: String,
}

fn default_interval() -> u64 {
    86_400
}

fn default_size_limit() -> u64 {
    16 * 1024 * 1024
}

/// Config-facing names for the two containers. They do not share a decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfiguredFormat {
    Mrs,
    Srs,
}

impl ConfiguredFormat {
    pub const fn kind(self) -> RuleFormatKind {
        match self {
            Self::Mrs => RuleFormatKind::Mrs,
            Self::Srs => RuleFormatKind::Srs,
        }
    }
}

impl RuleSourceConfig {
    pub fn validate(&self) -> RuleSourceResult<()> {
        if self.name.is_empty()
            || self.name.contains('/')
            || self.name.contains('\\')
            || self.name.contains('\0')
            || self.name == "."
            || self.name == ".."
        {
            return Err(RuleSourceError::InvalidConfig(format!(
                "name {:?} is empty or not a single path segment",
                self.name
            )));
        }
        validate_http_url(&self.url)?;
        if self.cache_dir.is_empty() {
            return Err(RuleSourceError::InvalidConfig("cache_dir is empty".into()));
        }
        if self.size_limit_bytes == 0 {
            return Err(RuleSourceError::InvalidConfig(
                "size_limit_bytes must be greater than 0".into(),
            ));
        }
        Ok(())
    }

    /// A URL may contain a query, but fragments are never sent to HTTP servers.
    pub fn request_target(&self) -> RuleSourceResult<String> {
        self.validate()?;
        let request = Url::parse(&self.url)
            .map_err(|error| RuleSourceError::InvalidUrl(error.to_string()))?;
        let mut path = request.path().to_string();
        if path.is_empty() {
            path.push('/');
        }
        if let Some(query) = request.query() {
            path.push('?');
            path.push_str(query);
        }
        Ok(path)
    }

    pub fn interval(&self) -> Option<Duration> {
        if self.interval_seconds == 0 {
            None
        } else {
            Some(Duration::from_secs(self.interval_seconds))
        }
    }
}

/// Accept only absolute `http` and `https` URLs with a host, no credentials,
/// and no fragment. Queries are allowed. This does not resolve DNS and does
/// not open a connection.
pub fn validate_http_url(url: &str) -> RuleSourceResult<()> {
    if url.contains('#') {
        return Err(RuleSourceError::InvalidUrl(format!(
            "{url:?} contains a fragment"
        )));
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| RuleSourceError::InvalidUrl(format!("{url:?} is not http(s)")))?;
    if rest.is_empty() || rest.starts_with('/') {
        return Err(RuleSourceError::InvalidUrl(format!("{url:?} has no host")));
    }
    let authority_end = rest
        .find(|character| character == '/' || character == '?')
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.contains('@') {
        return Err(RuleSourceError::InvalidUrl(format!(
            "{url:?} contains credentials"
        )));
    }
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped
            .split_once(']')
            .map(|(host, _)| host)
            .unwrap_or(stripped)
    } else {
        authority
            .split_once(':')
            .map(|(host, _)| host)
            .unwrap_or(authority)
    };
    if host.is_empty() || host.contains(' ') {
        return Err(RuleSourceError::InvalidUrl(format!(
            "{url:?} has an empty host"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_http_url;

    #[test]
    fn accepts_http_urls_with_queries() {
        assert!(validate_http_url("https://example.com/rules?version=2").is_ok());
        assert!(validate_http_url("http://example.com").is_ok());
    }

    #[test]
    fn rejects_credentials_and_fragments() {
        for url in [
            "https://user@example.com/rules",
            "https://user:secret@example.com/rules",
            "https://example.com/rules#section",
            "https://example.com/rules?version=2#section",
        ] {
            assert!(validate_http_url(url).is_err(), "accepted {url:?}");
        }
    }
}
