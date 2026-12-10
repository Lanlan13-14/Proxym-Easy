use std::net::IpAddr;
use std::sync::Arc;

use crate::config::{Config, Outbound, Rule};

#[derive(Clone)]
pub struct Router {
    config: Arc<Config>,
}

#[derive(Clone, Debug)]
pub struct Destination {
    pub host: String,
    pub port: u16,
}

impl Router {
    pub fn new(config: Arc<Config>) -> Self {
        Self { config }
    }

    pub fn select(&self, inbound: &str, destination: &Destination) -> &Outbound {
        let ip = destination.host.parse::<IpAddr>().ok();
        for rule in &self.config.routing.rules {
            if matches_rule(rule, inbound, destination, ip) {
                if let Some(outbound) = self.find(&rule.outbound) {
                    return outbound;
                }
            }
        }
        let fallback = self.config.inbounds.iter().find_map(|item| match item {
            crate::config::Inbound::Socks(v) if v.tag == inbound => Some(v.outbound.as_str()),
            crate::config::Inbound::VlessEnc(v) if v.tag == inbound => Some(v.outbound.as_str()),
            _ => None,
        });
        fallback
            .and_then(|tag| self.find(tag))
            .unwrap_or(&self.config.outbounds[0])
    }

    fn find(&self, tag: &str) -> Option<&Outbound> {
        self.config.outbounds.iter().find(|item| item.tag() == tag)
    }
}

fn matches_rule(rule: &Rule, inbound: &str, destination: &Destination, ip: Option<IpAddr>) -> bool {
    let inbound_ok = rule.inbound.is_empty() || rule.inbound.iter().any(|item| item == inbound);
    let domain_ok = rule.domain.is_empty()
        || rule.domain.iter().any(|suffix| {
            destination.host == *suffix || destination.host.ends_with(&format!(".{suffix}"))
        });
    let ip_ok = rule.ip.is_empty()
        || ip.is_some_and(|actual| {
            rule.ip
                .iter()
                .any(|expected| expected.parse::<IpAddr>().ok() == Some(actual))
        });
    let port_ok = rule.port.is_empty() || rule.port.contains(&destination.port);
    inbound_ok
        && domain_ok
        && ip_ok
        && port_ok
        && !(rule.inbound.is_empty()
            && rule.domain.is_empty()
            && rule.ip.is_empty()
            && rule.port.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DirectOutbound, Inbound, SocksAuth, SocksInbound};

    #[test]
    fn domain_rule_overrides_inbound_default() {
        let config = Config {
            log: Default::default(),
            runtime: Default::default(),
            dns: Default::default(),
            inbounds: vec![Inbound::Socks(SocksInbound {
                tag: "socks".into(),
                listen: "127.0.0.1".into(),
                port: 1080,
                authentication: SocksAuth::None,
                udp: false,
                outbound: "direct".into(),
            })],
            outbounds: vec![
                Outbound::Direct(DirectOutbound {
                    tag: "direct".into(),
                }),
                Outbound::Direct(DirectOutbound {
                    tag: "proxy".into(),
                }),
            ],
            routing: crate::config::Routing {
                rules: vec![Rule {
                    inbound: vec!["socks".into()],
                    domain: vec!["example.com".into()],
                    ip: vec![],
                    port: vec![],
                    outbound: "proxy".into(),
                }],
            },
        };
        let router = Router::new(Arc::new(config));
        assert_eq!(
            router
                .select(
                    "socks",
                    &Destination {
                        host: "a.example.com".into(),
                        port: 443
                    }
                )
                .tag(),
            "proxy"
        );
        assert_eq!(
            router
                .select(
                    "socks",
                    &Destination {
                        host: "other.test".into(),
                        port: 443
                    }
                )
                .tag(),
            "direct"
        );
    }
}
