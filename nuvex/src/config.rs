use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::vless_enc::{self, EncError};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: String,
        source: serde_yaml::Error,
    },
    #[error("{0}")]
    Invalid(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub dns: DnsConfig,
    #[serde(default)]
    pub inbounds: Vec<Inbound>,
    #[serde(default)]
    pub outbounds: Vec<Outbound>,
    #[serde(default)]
    pub routing: Routing,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default)]
    pub worker_threads: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DnsConfig {
    #[serde(default = "default_doh")]
    pub doh: String,
    #[serde(default)]
    pub bootstrap: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_retries")]
    pub retries: u8,
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl_seconds: u64,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            doh: default_doh(),
            bootstrap: Vec::new(),
            timeout_ms: default_timeout(),
            retries: default_retries(),
            cache_ttl_seconds: default_cache_ttl(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "protocol", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Inbound {
    Socks(SocksInbound),
    VlessEnc(VlessEncInbound),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SocksInbound {
    pub tag: String,
    #[serde(default = "default_listen")]
    pub listen: String,
    pub port: u16,
    #[serde(default)]
    pub authentication: SocksAuth,
    #[serde(default)]
    pub udp: bool,
    pub outbound: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(tag = "method", rename_all = "kebab-case", deny_unknown_fields)]
pub enum SocksAuth {
    #[default]
    None,
    Password {
        username: String,
        password: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VlessEncInbound {
    pub tag: String,
    #[serde(default = "default_listen")]
    pub listen: String,
    pub port: u16,
    pub uuid: String,
    pub decryption: String,
    #[serde(default)]
    pub encryption: Option<String>,
    #[serde(default)]
    pub share_host: Option<String>,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default = "default_network")]
    pub network: String,
    pub outbound: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "protocol", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Outbound {
    Direct(DirectOutbound),
    Socks(SocksOutbound),
    VlessEnc(VlessEncOutbound),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectOutbound {
    pub tag: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SocksOutbound {
    pub tag: String,
    pub address: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_udp")]
    pub udp: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VlessEncOutbound {
    pub tag: String,
    pub address: String,
    pub port: u16,
    pub uuid: String,
    pub encryption: String,
    #[serde(default = "default_network")]
    pub network: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    #[serde(default)]
    pub rules: Vec<Rule>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    #[serde(default)]
    pub inbound: Vec<String>,
    #[serde(default)]
    pub domain: Vec<String>,
    #[serde(default)]
    pub ip: Vec<String>,
    #[serde(default)]
    pub port: Vec<u16>,
    pub outbound: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let config: Self = serde_yaml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: Self = serde_yaml::from_str(text).map_err(|source| ConfigError::Parse {
            path: "<memory>".into(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.inbounds.is_empty() {
            return Err(ConfigError::Invalid(
                "at least one inbound is required".into(),
            ));
        }
        if self.outbounds.is_empty() {
            return Err(ConfigError::Invalid(
                "at least one outbound is required".into(),
            ));
        }
        let mut inbound_tags = Vec::new();
        for inbound in &self.inbounds {
            let (tag, outbound) = match inbound {
                Inbound::Socks(v) => {
                    check_auth(&v.authentication)?;
                    (v.tag.as_str(), v.outbound.as_str())
                }
                Inbound::VlessEnc(v) => {
                    vless_enc::parse_uuid(&v.uuid).map_err(invalid)?;
                    vless_enc::parse_encryption(&v.decryption, false).map_err(invalid)?;
                    if v.network != "tcp" {
                        return Err(ConfigError::Invalid(format!(
                            "{}: only tcp transport is implemented",
                            v.tag
                        )));
                    }
                    (v.tag.as_str(), v.outbound.as_str())
                }
            };
            if !inbound_tags.contains(&tag) {
                inbound_tags.push(tag);
            } else {
                return Err(ConfigError::Invalid(format!(
                    "duplicate inbound tag: {tag}"
                )));
            }
            if !self.outbounds.iter().any(|item| item.tag() == outbound) {
                return Err(ConfigError::Invalid(format!(
                    "{tag}: outbound {outbound} does not exist"
                )));
            }
        }
        let mut outbound_tags = Vec::new();
        for outbound in &self.outbounds {
            let tag = outbound.tag();
            if outbound_tags.contains(&tag) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate outbound tag: {tag}"
                )));
            }
            outbound_tags.push(tag);
            if let Outbound::Socks(v) = outbound {
                if (!v.username.is_empty() || !v.password.is_empty())
                    && (v.username.is_empty() || v.username.len() > 255 || v.password.len() > 255)
                {
                    return Err(ConfigError::Invalid(format!(
                        "{tag}: SOCKS username/password length is invalid"
                    )));
                }
            }
            if let Outbound::VlessEnc(v) = outbound {
                vless_enc::parse_uuid(&v.uuid).map_err(invalid)?;
                vless_enc::parse_encryption(&v.encryption, true).map_err(invalid)?;
                if v.network != "tcp" {
                    return Err(ConfigError::Invalid(format!(
                        "{tag}: only tcp transport is implemented"
                    )));
                }
            }
        }
        for rule in &self.routing.rules {
            if !self
                .outbounds
                .iter()
                .any(|item| item.tag() == rule.outbound)
            {
                return Err(ConfigError::Invalid(format!(
                    "routing outbound {} does not exist",
                    rule.outbound
                )));
            }
        }
        Ok(())
    }
}

impl Outbound {
    pub fn tag(&self) -> &str {
        match self {
            Self::Direct(v) => &v.tag,
            Self::Socks(v) => &v.tag,
            Self::VlessEnc(v) => &v.tag,
        }
    }
}

fn check_auth(auth: &SocksAuth) -> Result<(), ConfigError> {
    if let SocksAuth::Password { username, password } = auth {
        if username.is_empty() || username.len() > 255 || password.len() > 255 {
            return Err(ConfigError::Invalid(
                "SOCKS username/password length is invalid".into(),
            ));
        }
    }
    Ok(())
}

fn invalid(error: EncError) -> ConfigError {
    ConfigError::Invalid(error.to_string())
}

pub fn default_path() -> PathBuf {
    let local = PathBuf::from("config.yaml");
    if local.is_file() {
        local
    } else {
        PathBuf::from("/etc/nuvex/config.yaml")
    }
}

fn default_log_level() -> String {
    "info".into()
}
fn default_listen() -> String {
    "0.0.0.0".into()
}
fn default_network() -> String {
    "tcp".into()
}
fn default_udp() -> bool {
    true
}
fn default_doh() -> String {
    "https://dns.google/dns-query".into()
}
fn default_timeout() -> u64 {
    3000
}
fn default_retries() -> u8 {
    2
}
fn default_cache_ttl() -> u64 {
    300
}
