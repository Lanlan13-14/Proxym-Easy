use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hickory_resolver::config::{NameServerConfigGroup, ResolverConfig, ResolverOpts};
use hickory_resolver::name_server::TokioConnectionProvider;
use hickory_resolver::proto::xfer::Protocol;
use hickory_resolver::{Resolver, TokioResolver};
use thiserror::Error;
use url::Url;

use crate::config::DnsConfig;

#[derive(Debug, Error)]
pub enum DnsError {
    #[error("invalid DoH URL: {0}")]
    Url(String),
    #[error("DNS lookup failed for {name}: {source}")]
    Lookup {
        name: String,
        #[source]
        source: ResolveFailure,
    },
}

#[derive(Debug)]
pub struct ResolveFailure(pub String);

impl std::fmt::Display for ResolveFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}
impl std::error::Error for ResolveFailure {}

pub struct DnsClient {
    resolver: TokioResolver,
    cache: Mutex<HashMap<String, CacheEntry>>,
    ttl: Duration,
}

struct CacheEntry {
    addresses: Vec<IpAddr>,
    expires: Instant,
}

impl DnsClient {
    pub async fn new(config: &DnsConfig) -> Result<Self, DnsError> {
        let parsed = Url::parse(&config.doh).map_err(|e| DnsError::Url(e.to_string()))?;
        if parsed.scheme() != "https" || parsed.host_str().is_none() {
            return Err(DnsError::Url(
                "DoH URL must be https and include a host".into(),
            ));
        }
        let mut opts = ResolverOpts::default();
        opts.timeout = Duration::from_millis(config.timeout_ms.max(100));
        opts.attempts = config.retries.max(1) as usize;
        opts.cache_size = 0;
        let mut resolver_config = ResolverConfig::new();
        let bootstrap = bootstrap_ips(config);
        let group = if bootstrap.is_empty() {
            NameServerConfigGroup::from_ips_clear(&[], parsed.port().unwrap_or(443), true)
        } else {
            NameServerConfigGroup::from_ips_https(
                &bootstrap,
                parsed.port().unwrap_or(443),
                parsed.host_str().unwrap().into(),
                true,
            )
        };
        if group.is_empty() {
            resolver_config.add_name_server(hickory_resolver::config::NameServerConfig::new(
                SocketAddr::from(([8, 8, 8, 8], parsed.port().unwrap_or(443))),
                Protocol::Https,
            ));
        } else {
            let servers = group.iter().cloned().collect::<Vec<_>>();
            for server in servers {
                resolver_config.add_name_server(server);
            }
        }
        let builder =
            Resolver::builder_with_config(resolver_config, TokioConnectionProvider::default());
        let resolver = builder.with_options(opts).build();
        Ok(Self {
            resolver,
            cache: Mutex::new(HashMap::new()),
            ttl: Duration::from_secs(config.cache_ttl_seconds),
        })
    }

    pub async fn resolve(&self, name: &str) -> Result<Vec<IpAddr>, DnsError> {
        if let Ok(ip) = name.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap()
            .get(name)
            .filter(|entry| entry.expires > Instant::now())
        {
            return Ok(cached.addresses.clone());
        }
        let lookup = self
            .resolver
            .lookup_ip(name)
            .await
            .map_err(|source| DnsError::Lookup {
                name: name.to_owned(),
                source: ResolveFailure(format!("{source}")),
            })?;
        let addresses: Vec<IpAddr> = lookup.iter().collect();
        if addresses.is_empty() {
            return Err(DnsError::Lookup {
                name: name.to_owned(),
                source: ResolveFailure(String::from("empty response")),
            });
        }
        self.cache.lock().unwrap().insert(
            name.to_owned(),
            CacheEntry {
                addresses: addresses.clone(),
                expires: Instant::now() + self.ttl,
            },
        );
        Ok(addresses)
    }
}

fn bootstrap_ips(config: &DnsConfig) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for item in &config.bootstrap {
        if let Ok(ip) = item.parse::<IpAddr>() {
            out.push(ip);
        }
    }
    if out.is_empty() {
        out.push(IpAddr::from([8, 8, 8, 8]));
        out.push(IpAddr::from([1, 1, 1, 1]));
    }
    out
}
