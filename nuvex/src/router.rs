use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, RwLock};

use crate::config::{Config, Outbound, Rule};

#[derive(Clone)]
pub struct Router {
    config: Arc<Config>,
    /// One parsed generation. `select` clones the inner `Arc` and drops the
    /// read guard before the rule loop, so the guard is not held across the
    /// scan and `select` does not await.
    rule_sets: Arc<RwLock<Arc<HashMap<String, crate::rule_set::RuleSet>>>>,
}

#[derive(Clone, Debug)]
pub struct Destination {
    pub host: String,
    pub port: u16,
}

impl Router {
    pub fn new(config: Arc<Config>) -> Self {
        Self::with_rule_sets(config, HashMap::new())
    }

    pub fn with_rule_sets(
        config: Arc<Config>,
        rule_sets: HashMap<String, crate::rule_set::RuleSet>,
    ) -> Self {
        Self {
            config,
            rule_sets: Arc::new(RwLock::new(Arc::new(rule_sets))),
        }
    }

    /// Poison recovers the previous generation via `into_inner`. It does not
    /// replace that generation with an empty map.
    pub fn replace_rule_sets(&self, rule_sets: HashMap<String, crate::rule_set::RuleSet>) {
        *self
            .rule_sets
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Arc::new(rule_sets);
    }

    pub fn select(&self, inbound: &str, destination: &Destination) -> &Outbound {
        // IP literals stay addresses. Domain rules below borrow the original
        // host instead of allocating a lowercased copy.
        let ip = destination.host.parse::<IpAddr>().ok();
        let rule_sets = Arc::clone(
            &self
                .rule_sets
                .read()
                .unwrap_or_else(|error| error.into_inner()),
        );
        for rule in &self.config.routing.rules {
            if matches_rule(rule, inbound, destination, ip, &rule_sets) {
                if let Some(outbound) = self.find(&rule.outbound) {
                    return outbound;
                }
            }
        }
        let fallback = self.config.inbounds.iter().find_map(|item| match item {
            crate::config::Inbound::Socks(v) if v.tag == inbound => Some(v.outbound.as_str()),
            crate::config::Inbound::VlessEnc(v) if v.tag == inbound => Some(v.outbound.as_str()),
            crate::config::Inbound::Shadowsocks(v) if v.tag == inbound => Some(v.outbound.as_str()),
            crate::config::Inbound::Hysteria2(v) if v.tag == inbound => Some(v.outbound.as_str()),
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

fn matches_rule(
    rule: &Rule,
    inbound: &str,
    destination: &Destination,
    ip: Option<IpAddr>,
    rule_sets: &std::collections::HashMap<String, crate::rule_set::RuleSet>,
) -> bool {
    let inbound_ok = rule.inbound.is_empty() || rule.inbound.iter().any(|item| item == inbound);
    // Stripped once per rule and reused by every domain predicate and every
    // rule-set lookup. The bytes are not copied or lowercased.
    let host = destination
        .host
        .strip_suffix('.')
        .unwrap_or(&destination.host);
    let domain_ok = rule.domain.is_empty()
        || (!host.is_empty()
            && rule
                .domain
                .iter()
                .any(|suffix| domain_matches(host, suffix)));
    let ip_ok = rule.ip.is_empty()
        || ip.is_some_and(|actual| rule.ip.iter().any(|expected| matches_ip(expected, actual)));
    let port_ok = rule.port.is_empty() || rule.port.contains(&destination.port);
    let rule_set_ok = rule.rule_set.is_empty()
        || rule.rule_set.iter().any(|name| {
            rule_sets
                .get(name)
                .is_some_and(|set| set.matches(host, ip, destination.port))
        });
    inbound_ok
        && domain_ok
        && ip_ok
        && port_ok
        && rule_set_ok
        && !(rule.inbound.is_empty()
            && rule.domain.is_empty()
            && rule.ip.is_empty()
            && rule.port.is_empty()
            && rule.rule_set.is_empty())
}

/// ASCII-case-insensitive, label-bounded suffix match.
///
/// `host` already has one trailing dot removed. The pattern drops one leading
/// dot and one trailing dot, which is the previous normalization. Neither
/// side allocates a lowercased `String`.
fn domain_matches(host: &str, pattern: &str) -> bool {
    let suffix = pattern.strip_prefix('.').unwrap_or(pattern);
    let suffix = suffix.strip_suffix('.').unwrap_or(suffix);
    if suffix.is_empty() || host.len() < suffix.len() {
        return false;
    }
    let (boundary, host_tail) = if host.len() == suffix.len() {
        (true, host)
    } else {
        let split = host.len() - suffix.len();
        (host.as_bytes()[split - 1] == b'.', &host[split..])
    };
    boundary && eq_ascii_ignore_case(host_tail, suffix)
}

fn eq_ascii_ignore_case(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .all(|(a, b)| a.to_ascii_lowercase() == b.to_ascii_lowercase())
}

fn matches_ip(expected: &str, actual: IpAddr) -> bool {
    if expected.parse::<IpAddr>().ok() == Some(actual) {
        return true;
    }
    let Some((address, prefix)) = expected.split_once('/') else {
        return false;
    };
    let (Ok(network), Ok(prefix)) = (address.parse::<IpAddr>(), prefix.parse::<u8>()) else {
        return false;
    };
    match (network, actual) {
        (IpAddr::V4(network), IpAddr::V4(actual)) if prefix <= 32 => {
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix))
            };
            u32::from(network) & mask == u32::from(actual) & mask
        }
        (IpAddr::V6(network), IpAddr::V6(actual)) if prefix <= 128 => {
            let mask = if prefix == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(prefix))
            };
            u128::from(network) & mask == u128::from(actual) & mask
        }
        _ => false,
    }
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
                    rule_set: vec![],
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

    #[test]
    fn domain_matching_is_case_insensitive_and_label_aware() {
        let rule = Rule {
            inbound: vec![],
            domain: vec!["EXAMPLE.COM".into()],
            ip: vec![],
            port: vec![],
            rule_set: vec![],
            outbound: "proxy".into(),
        };
        let destination = |host: &str| Destination {
            host: host.into(),
            port: 443,
        };
        assert!(matches_rule(
            &rule,
            "in",
            &destination("WWW.ExAmPlE.cOm."),
            None,
            &Default::default(),
        ));
        assert!(matches_rule(
            &rule,
            "in",
            &destination("example.com"),
            None,
            &Default::default(),
        ));
        assert!(!matches_rule(
            &rule,
            "in",
            &destination("notexample.com"),
            None,
            &Default::default(),
        ));
        assert!(!matches_rule(
            &rule,
            "in",
            &destination("example.com.evil"),
            None,
            &Default::default(),
        ));
        assert!(domain_matches("a.example.com", ".Example.COM."));
        assert!(!domain_matches("example.com", "."));
        assert!(!domain_matches("", "example.com"));
    }

    #[test]
    fn empty_rule_and_missing_rule_set_do_not_match() {
        let empty = Rule {
            inbound: vec![],
            domain: vec![],
            ip: vec![],
            port: vec![],
            rule_set: vec![],
            outbound: "proxy".into(),
        };
        let named = Rule {
            inbound: vec![],
            domain: vec![],
            ip: vec![],
            port: vec![],
            rule_set: vec!["geo".into()],
            outbound: "proxy".into(),
        };
        let destination = Destination {
            host: "WWW.Example.COM.".into(),
            port: 853,
        };
        assert!(!matches_rule(
            &empty,
            "in",
            &destination,
            None,
            &HashMap::new()
        ));
        assert!(!matches_rule(
            &named,
            "in",
            &destination,
            None,
            &HashMap::new()
        ));
        assert!(!matches_rule(
            &named,
            "in",
            &Destination {
                host: "192.0.2.17".into(),
                port: 853,
            },
            "192.0.2.17".parse().ok(),
            &HashMap::new(),
        ));
    }

    #[test]
    fn rule_set_replacement_publishes_a_whole_generation() {
        let router = Router::new(Arc::new(Config {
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
            outbounds: vec![Outbound::Direct(DirectOutbound {
                tag: "direct".into(),
            })],
            routing: crate::config::Routing {
                rule_sets: vec![],
                rules: vec![],
            },
        }));
        let writer = router.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..32 {
                writer.replace_rule_sets(HashMap::new());
            }
        });
        let destination = Destination {
            host: "WWW.Example.COM.".into(),
            port: 443,
        };
        for _ in 0..64 {
            let seen = Arc::clone(
                &router
                    .rule_sets
                    .read()
                    .unwrap_or_else(|error| error.into_inner()),
            );
            assert!(seen.is_empty());
            assert_eq!(router.select("socks", &destination).tag(), "direct");
        }
        handle.join().expect("generation writer");
    }

    #[test]
    fn ip_rules_match_exact_addresses_and_cidrs() {
        let rule = |ip: &str| Rule {
            inbound: vec![],
            domain: vec![],
            ip: vec![ip.into()],
            port: vec![],
            rule_set: vec![],
            outbound: "proxy".into(),
        };
        assert!(matches_ip("192.0.2.0/24", "192.0.2.17".parse().unwrap()));
        assert!(!matches_ip("192.0.2.0/24", "192.0.3.17".parse().unwrap()));
        assert!(matches_ip("2001:db8::/32", "2001:db8::1".parse().unwrap()));
        assert!(matches_ip("192.0.2.17", "192.0.2.17".parse().unwrap()));
        assert!(!matches_ip("192.0.2.0/33", "192.0.2.17".parse().unwrap()));
        assert!(!matches_ip("192.0.2.0/24", "2001:db8::1".parse().unwrap()));

        let ipv6_rule = rule("2001:db8::/32");
        assert!(matches_rule(
            &ipv6_rule,
            "in",
            &Destination {
                host: "2001:db8::1234".into(),
                port: 443,
            },
            "2001:db8::1234".parse().ok(),
            &Default::default(),
        ));
    }
}
