//! Default-deny L7 egress policy compiler targeting `atenet-egress` as an external PEP.
//!
//! Compiles a turn's manifest endpoint allowlist and deny overrides into typed host/port/access
//! rules scoped to one `(atespace, actor)` identity. Fails closed on `tls_skip_endpoints` or
//! malformed entries rather than degrading TLS or widening egress.

use crucible::knobs::Harness;
use crucible::manifest::OpenshellCfg;
use crucible::openshell::policy::{default_endpoints, resolve_endpoints};
use serde::{Deserialize, Serialize};

/// Permitted HTTP access level on an allowed egress destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum EgressAccess {
    ReadOnly,
    ReadWrite,
    Full,
}

impl EgressAccess {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "read-only" => Some(Self::ReadOnly),
            "read-write" => Some(Self::ReadWrite),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Default action applied by `atenet-egress` when no allow rule matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DefaultAction {
    Deny,
}

/// One typed host/port/access egress rule for `atenet-egress`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EgressRule {
    pub host: String,
    pub port: u16,
    pub access: EgressAccess,
}

/// Compiled default-deny L7 egress policy bound to one Substrate actor identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubstrateEgressPolicy {
    pub atespace: String,
    pub actor: String,
    pub default_action: DefaultAction,
    pub allow: Vec<EgressRule>,
    pub deny: Vec<EgressRule>,
}

/// Why a turn's egress policy could not be compiled for `atenet-egress`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum EgressCompileError {
    #[error(
        "atenet-egress cannot disable TLS verification for tls_skip_endpoints entry {endpoint:?}; \
         remove it or select openshell"
    )]
    TlsSkipUnsupported { endpoint: String },
    #[error("invalid egress endpoint {entry:?}: {reason}")]
    InvalidEndpoint { entry: String, reason: &'static str },
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label.starts_with(|c: char| c.is_ascii_alphanumeric())
        && label.ends_with(|c: char| c.is_ascii_alphanumeric())
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn is_valid_substrate_hostname(host: &str) -> bool {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if normalized == "*" {
        return true;
    }
    let rest = normalized.strip_prefix("*.").unwrap_or(&normalized);
    !rest.is_empty() && rest.split('.').all(is_valid_dns_label)
}

fn parse_rule(entry: &str) -> Result<EgressRule, EgressCompileError> {
    let trimmed = entry.trim();
    let mut parts = trimmed.split(':');
    let host = parts
        .next()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| EgressCompileError::InvalidEndpoint {
            entry: entry.to_owned(),
            reason: "expected host:port[:access]",
        })?;
    let port_raw = parts
        .next()
        .ok_or_else(|| EgressCompileError::InvalidEndpoint {
            entry: entry.to_owned(),
            reason: "missing port in host:port[:access]",
        })?;
    let port = port_raw
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| EgressCompileError::InvalidEndpoint {
            entry: entry.to_owned(),
            reason: "port must be an integer in 1..=65535",
        })?;
    let access = match parts.next() {
        Some(raw) => {
            EgressAccess::parse(raw).ok_or_else(|| EgressCompileError::InvalidEndpoint {
                entry: entry.to_owned(),
                reason: "access must be read-only, read-write, or full",
            })?
        }
        None => EgressAccess::Full,
    };
    if parts.next().is_some() {
        return Err(EgressCompileError::InvalidEndpoint {
            entry: entry.to_owned(),
            reason: "unexpected extra ':' segment",
        });
    }
    Ok(EgressRule {
        host: host.to_owned(),
        port,
        access,
    })
}

impl SubstrateEgressPolicy {
    pub(crate) fn compile(
        atespace: &str,
        actor: &str,
        cfg: &OpenshellCfg,
        harness: Harness,
    ) -> Result<Self, EgressCompileError> {
        if let Some(skip) = cfg.tls_skip_endpoints.first() {
            return Err(EgressCompileError::TlsSkipUnsupported {
                endpoint: skip.clone(),
            });
        }
        let defaults: Vec<&'static str> = default_endpoints(harness)
            .into_iter()
            .filter(|entry| {
                let ok = parse_rule(entry)
                    .map(|r| is_valid_substrate_hostname(&r.host))
                    .unwrap_or(false);
                if !ok {
                    tracing::warn!(
                        entry,
                        "omitting built-in default endpoint unsupported by Substrate EgressPolicy wildcard grammar"
                    );
                }
                ok
            })
            .collect();
        let allow = resolve_endpoints(cfg, &defaults)
            .into_iter()
            .map(|entry| {
                let rule = parse_rule(&entry)?;
                if !is_valid_substrate_hostname(&rule.host) {
                    return Err(EgressCompileError::InvalidEndpoint {
                        entry,
                        reason: "hostname must be a DNS name, '*', or '*.<dns-name>' for Substrate EgressPolicy",
                    });
                }
                Ok(rule)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let deny = cfg
            .deny_endpoints
            .iter()
            .map(|entry| parse_rule(entry))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            atespace: atespace.to_owned(),
            actor: actor.to_owned(),
            default_action: DefaultAction::Deny,
            allow,
            deny,
        })
    }

    pub(crate) fn digest(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        crucible_contract::artifact::sha256_hex(&json)
    }

    pub(crate) fn to_proto_rules(&self) -> Vec<crucible::ateapi::EgressRule> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::with_capacity(self.allow.len());
        for rule in &self.allow {
            let host = rule.host.trim_end_matches('.').to_ascii_lowercase();
            if !seen.insert((host.clone(), rule.port)) {
                continue;
            }
            let ports = Some(crucible::ateapi::Ports {
                numbers: vec![i32::from(rule.port)],
            });
            let hostnames = vec![host];
            let proto_rule = if rule.port == 80 {
                crucible::ateapi::EgressRule {
                    http: Some(crucible::ateapi::HttpRule {
                        hostnames,
                        ports,
                        effects: None,
                    }),
                    https: None,
                    tls_passthrough: None,
                }
            } else {
                crucible::ateapi::EgressRule {
                    http: None,
                    https: None,
                    tls_passthrough: Some(crucible::ateapi::TlsPassthroughRule {
                        hostnames,
                        ports,
                    }),
                }
            };
            out.push(proto_rule);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use crucible::knobs::Harness;
    use crucible::manifest::OpenshellCfg;

    use crate::substrate::egress::{
        DefaultAction, EgressAccess, EgressCompileError, EgressRule, SubstrateEgressPolicy,
    };

    #[test]
    fn compiles_default_deny_allow_and_deny_rules_with_deterministic_digest() {
        let cfg = OpenshellCfg {
            endpoints: vec![
                "api.anthropic.com:443:read-write".into(),
                "crates.io:443:read-only".into(),
            ],
            deny_endpoints: vec!["github.com:443:full".into()],
            inherit_defaults: false,
            ..OpenshellCfg::default()
        };
        let first = SubstrateEgressPolicy::compile("crucible-spike", "act-1", &cfg, Harness::Pi)
            .expect("compile");
        let second = SubstrateEgressPolicy::compile("crucible-spike", "act-1", &cfg, Harness::Pi)
            .expect("compile");
        assert_eq!(first, second);
        assert_eq!(first.digest(), second.digest());
        assert_eq!(first.default_action, DefaultAction::Deny);
        assert_eq!(
            first.allow,
            vec![
                EgressRule {
                    host: "api.anthropic.com".into(),
                    port: 443,
                    access: EgressAccess::ReadWrite,
                },
                EgressRule {
                    host: "crates.io".into(),
                    port: 443,
                    access: EgressAccess::ReadOnly,
                },
            ]
        );
        assert_eq!(
            first.deny,
            vec![EgressRule {
                host: "github.com".into(),
                port: 443,
                access: EgressAccess::Full,
            }]
        );
    }

    #[test]
    fn refuses_tls_skip_endpoints_and_malformed_entries_fail_closed() {
        let tls_skip = OpenshellCfg {
            tls_skip_endpoints: vec!["internal.corp:443".into()],
            inherit_defaults: false,
            ..OpenshellCfg::default()
        };
        assert_eq!(
            SubstrateEgressPolicy::compile("ns", "act-1", &tls_skip, Harness::Pi).unwrap_err(),
            EgressCompileError::TlsSkipUnsupported {
                endpoint: "internal.corp:443".into(),
            }
        );

        let bad_port = OpenshellCfg {
            endpoints: vec!["example.com:0:read-only".into()],
            inherit_defaults: false,
            ..OpenshellCfg::default()
        };
        assert!(matches!(
            SubstrateEgressPolicy::compile("ns", "act-1", &bad_port, Harness::Pi).unwrap_err(),
            EgressCompileError::InvalidEndpoint { .. }
        ));

        let partial_wildcard = OpenshellCfg {
            endpoints: vec!["*-custom.example.com:443:read-only".into()],
            inherit_defaults: false,
            ..OpenshellCfg::default()
        };
        assert!(matches!(
            SubstrateEgressPolicy::compile("ns", "act-1", &partial_wildcard, Harness::Pi)
                .unwrap_err(),
            EgressCompileError::InvalidEndpoint { .. }
        ));

        let inherited =
            SubstrateEgressPolicy::compile("ns", "act-1", &OpenshellCfg::default(), Harness::Pi)
                .expect("inherited defaults omit partial wildcards without widening");
        assert!(inherited.allow.iter().all(|r| !r.host.starts_with("*-")));
    }

    #[test]
    fn converts_compiled_rules_to_ateapi_proto_rules() {
        let cfg = OpenshellCfg {
            endpoints: vec![
                "api.anthropic.com:443:read-write".into(),
                "mirror.internal:80:read-only".into(),
            ],
            inherit_defaults: false,
            ..OpenshellCfg::default()
        };
        let policy = SubstrateEgressPolicy::compile("ns", "act-1", &cfg, Harness::Pi)
            .expect("compile policy");
        let rules = policy.to_proto_rules();
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[0].tls_passthrough.as_ref().map(|r| &r.hostnames),
            Some(&vec!["api.anthropic.com".to_owned()])
        );
        assert_eq!(
            rules[0]
                .tls_passthrough
                .as_ref()
                .and_then(|r| r.ports.as_ref())
                .map(|p| &p.numbers),
            Some(&vec![443])
        );
        assert_eq!(
            rules[1].http.as_ref().map(|r| &r.hostnames),
            Some(&vec!["mirror.internal".to_owned()])
        );
        assert_eq!(
            rules[1]
                .http
                .as_ref()
                .and_then(|r| r.ports.as_ref())
                .map(|p| &p.numbers),
            Some(&vec![80])
        );
    }
}
