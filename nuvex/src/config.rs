use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::shadowsocks;
use crate::vless_enc;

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
    /// Optional recursive DNS listener; absent means no DNS server overhead.
    #[serde(default)]
    pub server: Option<DnsServerConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DnsServerConfig {
    #[serde(default = "default_dns_listen")]
    pub listen: String,
    #[serde(default)]
    pub routes: Vec<DnsServerRoute>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DnsServerRoute {
    /// Numeric DNS QTYPE values; omitted matches all types.
    #[serde(default)]
    pub qtypes: Option<Vec<u16>>,
    /// HTTPS DoH endpoint used for this route.
    pub doh: String,
    #[serde(default)]
    pub bootstrap: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_retries")]
    pub retries: u8,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            doh: default_doh(),
            bootstrap: Vec::new(),
            timeout_ms: default_timeout(),
            retries: default_retries(),
            cache_ttl_seconds: default_cache_ttl(),
            server: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "protocol", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Inbound {
    Socks(SocksInbound),
    VlessEnc(VlessEncInbound),
    Shadowsocks(ShadowsocksInbound),
    Hysteria2(Hysteria2Inbound),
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
    /// Required and path-absolute when `network` is `ws`; ignored for TCP only if absent.
    #[serde(default)]
    pub ws_path: Option<String>,
    /// Present only when this listener terminates TLS before the VLESS stream.
    #[serde(default)]
    pub tls: Option<VlessTlsInbound>,
    pub outbound: String,
}

/// Server certificate used after TCP accept and before WebSocket or VLESS.
///
/// `alpn` omitted means `h2` and `http/1.1`, which is Xray's empty
/// `NextProtocol` default in `transport/internet/tls/config.go`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VlessTlsInbound {
    pub certificate: String,
    pub private_key: String,
    #[serde(default)]
    pub alpn: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "protocol", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Outbound {
    Direct(DirectOutbound),
    Socks(SocksOutbound),
    VlessEnc(VlessEncOutbound),
    Shadowsocks(ShadowsocksOutbound),
    Hysteria2(Hysteria2Outbound),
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
pub struct ShadowsocksInbound {
    pub tag: String,
    #[serde(default = "default_listen")]
    pub listen: String,
    pub port: u16,
    pub method: String,
    pub password: String,
    pub outbound: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hysteria2Inbound {
    pub tag: String,
    #[serde(default = "default_listen")]
    pub listen: String,
    pub port: u16,
    pub password: String,
    /// Path to the PEM certificate file.
    pub certificate: String,
    /// Path to the PEM private key file.
    pub private_key: String,
    pub outbound: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShadowsocksOutbound {
    pub tag: String,
    pub address: String,
    pub port: u16,
    pub method: String,
    pub password: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hysteria2Outbound {
    pub tag: String,
    pub address: String,
    pub port: u16,
    pub password: String,
    pub server_name: String,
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
    /// Required and path-absolute when `network` is `ws`.
    #[serde(default)]
    pub ws_path: Option<String>,
    /// Present only when the dialer speaks TLS before WebSocket or VLESS.
    #[serde(default)]
    pub tls: Option<VlessTlsOutbound>,
    /// Send Xray command 3 (`v1.mux.cool`) and carry many targets over one
    /// connection. TCP children are streams split at 8 KiB; UDP children carry
    /// one whole datagram per frame with its own address, so a SOCKS UDP
    /// association or a VLESS UDP stream works through Mux too.
    ///
    /// Limits: one carrier per outbound tag, at most 1024 children per
    /// carrier, bounded queues, and a 60 second idle timeout with no children.
    /// The default is one TCP target per connection.
    #[serde(default)]
    pub mux: bool,
}

/// Client TLS settings. There is no option to skip certificate verification.
///
/// `server_name` is the Xray `serverName` (SNI and certificate identity).
/// `alpn` omitted means `http/1.1` for WebSocket and `h2`, `http/1.1` for raw
/// TCP, matching `websocket/dialer.go` and `GetTLSConfig`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VlessTlsOutbound {
    pub server_name: String,
    #[serde(default)]
    pub alpn: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    #[serde(default)]
    pub rule_sets: Vec<crate::rule_sources::RuleSourceConfig>,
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
    #[serde(default)]
    pub rule_set: Vec<String>,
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
        if self.runtime.worker_threads == Some(0) {
            return Err(ConfigError::Invalid(
                "runtime.worker_threads must be at least 1".into(),
            ));
        }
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
            let (tag, listen, port, outbound) = match inbound {
                Inbound::Socks(v) => {
                    check_auth(&v.authentication)?;
                    (
                        v.tag.as_str(),
                        v.listen.as_str(),
                        v.port,
                        v.outbound.as_str(),
                    )
                }
                Inbound::Shadowsocks(v) => {
                    let method =
                        shadowsocks::Method::parse(&v.method).map_err(ConfigError::Invalid)?;
                    if v.password.is_empty() {
                        return Err(invalid(format!("{}: password is required", v.tag)));
                    }
                    if method.is_2022() {
                        shadowsocks::parse_psk(ss2022_method(method)?, &v.password)
                            .map_err(ConfigError::Invalid)?;
                    }
                    (
                        v.tag.as_str(),
                        v.listen.as_str(),
                        v.port,
                        v.outbound.as_str(),
                    )
                }
                Inbound::Hysteria2(v) => {
                    if v.password.is_empty() {
                        return Err(invalid(format!("{}: password is required", v.tag)));
                    }
                    let cert = std::fs::read(&v.certificate).map_err(|error| {
                        invalid(format!("{}: cannot read certificate: {error}", v.tag))
                    })?;
                    let key = std::fs::read(&v.private_key).map_err(|error| {
                        invalid(format!("{}: cannot read private key: {error}", v.tag))
                    })?;
                    let certificates = rustls_pemfile::certs(&mut cert.as_slice())
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|error| {
                            invalid(format!("{}: invalid certificate PEM: {error}", v.tag))
                        })?;
                    let private_key =
                        rustls_pemfile::private_key(&mut key.as_slice()).map_err(|error| {
                            invalid(format!("{}: invalid private key PEM: {error}", v.tag))
                        })?;
                    if certificates.is_empty() || private_key.is_none() {
                        return Err(invalid(format!(
                            "{}: PEM must contain a certificate and supported private key",
                            v.tag
                        )));
                    }
                    (
                        v.tag.as_str(),
                        v.listen.as_str(),
                        v.port,
                        v.outbound.as_str(),
                    )
                }
                Inbound::VlessEnc(v) => {
                    vless_enc::parse_uuid(&v.uuid).map_err(invalid)?;
                    vless_enc::parse_encryption(&v.decryption, false).map_err(invalid)?;
                    match v.network.as_str() {
                        "tcp" if v.ws_path.is_none() => {}
                        "ws" if v
                            .ws_path
                            .as_deref()
                            .is_some_and(|path| path.starts_with('/')) => {}
                        "ws" => {
                            return Err(invalid(format!(
                                "{}: ws_path must start with / for WebSocket transport",
                                v.tag
                            )));
                        }
                        "tcp" => {
                            return Err(invalid(format!(
                                "{}: ws_path is only valid with network ws",
                                v.tag
                            )));
                        }
                        _ => {
                            return Err(ConfigError::Invalid(format!(
                                "{}: network must be tcp or ws",
                                v.tag
                            )));
                        }
                    }
                    if let Some(tls) = &v.tls {
                        validate_vless_tls_files(&v.tag, &tls.certificate, &tls.private_key)?;
                        validate_alpn(&v.tag, &tls.alpn)?;
                    }
                    (
                        v.tag.as_str(),
                        v.listen.as_str(),
                        v.port,
                        v.outbound.as_str(),
                    )
                }
            };
            validate_tag(tag)?;
            if listen.is_empty() || listen.parse::<std::net::IpAddr>().is_err() || port == 0 {
                return Err(ConfigError::Invalid(format!(
                    "{tag}: invalid listen IP address or port"
                )));
            }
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
            validate_tag(tag)?;
            if outbound_tags.contains(&tag) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate outbound tag: {tag}"
                )));
            }
            outbound_tags.push(tag);
            match outbound {
                Outbound::Direct(_) => {}
                Outbound::Socks(v) => {
                    if v.address.is_empty() || v.port == 0 {
                        return Err(ConfigError::Invalid(format!(
                            "{tag}: invalid SOCKS endpoint"
                        )));
                    }
                    if (!v.username.is_empty() || !v.password.is_empty())
                        && (v.username.is_empty()
                            || v.username.len() > 255
                            || v.password.len() > 255)
                    {
                        return Err(ConfigError::Invalid(format!(
                            "{tag}: SOCKS username/password length is invalid"
                        )));
                    }
                }
                Outbound::Hysteria2(v) => {
                    if v.password.is_empty()
                        || v.address.is_empty()
                        || v.server_name.is_empty()
                        || v.server_name.parse::<std::net::IpAddr>().is_err()
                            && !valid_dns_name(&v.server_name)
                    {
                        return Err(ConfigError::Invalid(format!(
                            "{tag}: invalid Hysteria2 endpoint or password"
                        )));
                    }
                }
                Outbound::Shadowsocks(v) => {
                    let method =
                        shadowsocks::Method::parse(&v.method).map_err(ConfigError::Invalid)?;
                    if v.address.is_empty() || v.port == 0 || v.password.is_empty() {
                        return Err(ConfigError::Invalid(format!(
                            "{tag}: invalid Shadowsocks endpoint or password"
                        )));
                    }
                    if method.is_2022() {
                        shadowsocks::parse_psk(ss2022_method(method)?, &v.password)
                            .map_err(ConfigError::Invalid)?;
                    }
                }
                Outbound::VlessEnc(v) => {
                    vless_enc::parse_uuid(&v.uuid).map_err(invalid)?;
                    vless_enc::parse_encryption(&v.encryption, true).map_err(invalid)?;
                    if v.address.is_empty() || v.port == 0 {
                        return Err(ConfigError::Invalid(format!(
                            "{tag}: invalid VLESS ENC endpoint"
                        )));
                    }
                    match v.network.as_str() {
                        "tcp" if v.ws_path.is_none() => {}
                        "ws" if v
                            .ws_path
                            .as_deref()
                            .is_some_and(|path| path.starts_with('/')) => {}
                        "ws" => {
                            return Err(invalid(format!(
                                "{tag}: ws_path must start with / for WebSocket transport"
                            )));
                        }
                        "tcp" => {
                            return Err(invalid(format!(
                                "{tag}: ws_path is only valid with network ws"
                            )));
                        }
                        _ => {
                            return Err(ConfigError::Invalid(format!(
                                "{tag}: network must be tcp or ws"
                            )));
                        }
                    }
                    if let Some(tls) = &v.tls {
                        if tls.server_name.is_empty()
                            || (tls.server_name.parse::<std::net::IpAddr>().is_err()
                                && !valid_dns_name(&tls.server_name))
                        {
                            return Err(invalid(format!(
                                "{tag}: tls.server_name must be a DNS name or IP address"
                            )));
                        }
                        validate_alpn(tag, &tls.alpn)?;
                    }
                }
            }
        }
        for source in &self.routing.rule_sets {
            source
                .validate()
                .map_err(|error| ConfigError::Invalid(error.to_string()))?;
        }
        let source_names: Vec<&str> = self
            .routing
            .rule_sets
            .iter()
            .map(|source| source.name.as_str())
            .collect();
        for rule in &self.routing.rules {
            if rule.inbound.is_empty()
                && rule.domain.is_empty()
                && rule.ip.is_empty()
                && rule.port.is_empty()
                && rule.rule_set.is_empty()
            {
                return Err(ConfigError::Invalid(
                    "routing rule must contain at least one condition".into(),
                ));
            }
            for name in &rule.rule_set {
                if !source_names.contains(&name.as_str()) {
                    return Err(ConfigError::Invalid(format!(
                        "routing rule set {name} does not exist"
                    )));
                }
            }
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
        if let Some(server) = &self.dns.server {
            server
                .listen
                .parse::<std::net::SocketAddr>()
                .map_err(|error| {
                    ConfigError::Invalid(format!("invalid DNS server listen address: {error}"))
                })?;
            if server.routes.is_empty() {
                return Err(ConfigError::Invalid(
                    "dns.server.routes must contain at least one route".into(),
                ));
            }
            for route in &server.routes {
                let parsed = url::Url::parse(&route.doh).map_err(|error| {
                    ConfigError::Invalid(format!("invalid DNS route DoH URL: {error}"))
                })?;
                if parsed.scheme() != "https" || parsed.host_str().is_none() {
                    return Err(ConfigError::Invalid(
                        "DNS route DoH URL must be HTTPS and include a host".into(),
                    ));
                }
                let bootstrap = route
                    .bootstrap
                    .iter()
                    .map(|ip| ip.parse::<std::net::IpAddr>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| {
                        ConfigError::Invalid(format!("invalid DNS route bootstrap IP: {error}"))
                    })?;
                if bootstrap.is_empty() {
                    return Err(ConfigError::Invalid(
                        "DNS route bootstrap must contain at least one IP address".into(),
                    ));
                }
                if route.qtypes.as_ref().is_some_and(Vec::is_empty) {
                    return Err(ConfigError::Invalid(
                        "DNS route qtypes must be omitted or contain at least one type".into(),
                    ));
                }
                if route.timeout_ms == 0 || route.retries == 0 {
                    return Err(ConfigError::Invalid(
                        "DNS route timeout_ms and retries must be non-zero".into(),
                    ));
                }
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
            Self::Shadowsocks(v) => &v.tag,
            Self::Hysteria2(v) => &v.tag,
        }
    }
}

fn valid_dns_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn ss2022_method(method: shadowsocks::Method) -> Result<shadowsocks::Ss2022Method, ConfigError> {
    match method {
        shadowsocks::Method::Aes128Gcm2022 => Ok(shadowsocks::Ss2022Method::Aes128Gcm),
        shadowsocks::Method::Aes256Gcm2022 => Ok(shadowsocks::Ss2022Method::Aes256Gcm),
        shadowsocks::Method::Chacha20Poly1305_2022 => {
            Ok(shadowsocks::Ss2022Method::Chacha20Poly1305)
        }
        _ => Err(ConfigError::Invalid("not a Shadowsocks 2022 method".into())),
    }
}

fn validate_tag(tag: &str) -> Result<(), ConfigError> {
    if tag.trim().is_empty() {
        return Err(ConfigError::Invalid("tag must not be empty".into()));
    }
    Ok(())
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

fn invalid(error: impl ToString) -> ConfigError {
    ConfigError::Invalid(error.to_string())
}

fn validate_vless_tls_files(
    tag: &str,
    certificate: &str,
    private_key: &str,
) -> Result<(), ConfigError> {
    let cert = std::fs::read(certificate)
        .map_err(|error| invalid(format!("{tag}: cannot read certificate: {error}")))?;
    let key = std::fs::read(private_key)
        .map_err(|error| invalid(format!("{tag}: cannot read private key: {error}")))?;
    let certificates = crate::vless_tls::load_certificate_chain(&cert).map_err(invalid)?;
    let key = crate::vless_tls::load_private_key(&key).map_err(invalid)?;
    crate::vless_tls::server_config(certificates, key, None).map_err(invalid)?;
    Ok(())
}

fn validate_alpn(tag: &str, alpn: &[String]) -> Result<(), ConfigError> {
    if alpn
        .iter()
        .any(|value| value.is_empty() || value.len() > 255)
    {
        return Err(invalid(format!(
            "{tag}: each tls.alpn value must be 1 to 255 bytes"
        )));
    }
    Ok(())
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
fn default_dns_listen() -> String {
    "127.0.0.1:53".into()
}
