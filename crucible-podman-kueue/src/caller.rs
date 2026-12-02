//! Caller identity and validated resource names for `crucible-podman-kueue`.

use std::fmt;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NameError {
    #[error(
        "{what} {value:?} is not a DNS-1123 label (lowercase alphanumerics and '-', 1-63 chars)"
    )]
    NotDnsLabel { what: &'static str, value: String },
    #[error(
        "{what} {value:?} is not a label value (alphanumerics, '-', '_', '.', 1-63 chars, alphanumeric at both ends)"
    )]
    NotLabelValue { what: &'static str, value: String },
}

fn is_dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

fn is_label_value(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && s.bytes().last().is_some_and(|b| b.is_ascii_alphanumeric())
}

macro_rules! dns_label_newtype {
    ($name:ident, $what:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
        pub struct $name(String);

        impl $name {
            pub fn parse(value: &str) -> Result<Self, NameError> {
                if is_dns_label(value) {
                    Ok(Self(value.to_string()))
                } else {
                    Err(NameError::NotDnsLabel {
                        what: $what,
                        value: value.to_string(),
                    })
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

dns_label_newtype!(Namespace, "namespace");
dns_label_newtype!(QueueName, "queue");
dns_label_newtype!(Manager, "manager name");

impl Default for Manager {
    fn default() -> Self {
        Self(crate::config::DEFAULT_MANAGER.to_string())
    }
}

/// Run identifier stamped as a label on workloads a run creates.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub struct RunId(String);

impl RunId {
    pub fn parse(value: &str) -> Result<Self, NameError> {
        if is_label_value(value) {
            Ok(Self(value.to_string()))
        } else {
            Err(NameError::NotLabelValue {
                what: "run id",
                value: value.to_string(),
            })
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Human or principal subject who launched a run, sanitized to a valid label value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
pub struct Launcher(String);

impl Launcher {
    pub fn from_subject(subject: &str) -> Self {
        if is_label_value(subject) {
            return Self(subject.to_string());
        }
        use sha2::{Digest, Sha256};
        let hash = hex::encode(&Sha256::digest(subject.as_bytes())[..8]);
        let prefix: String = subject
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(40)
            .collect();
        let trimmed = prefix.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let value = match trimmed {
            "" => format!("u-{hash}"),
            p => format!("{p}-{hash}"),
        };
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Launcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Authenticated caller identity extracted from an access token or local session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub run_id: RunId,
    pub launched_by: Launcher,
    pub actor: Option<Launcher>,
    pub user: Option<String>,
    pub groups: Vec<String>,
    pub default_namespace: Option<Namespace>,
    pub is_run: bool,
}

/// Caller resolved to a specific namespace for one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub identity: Identity,
    pub namespace: Namespace,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Refusal {
    #[error("name a namespace: this token has no default namespace")]
    NamespaceRequired,
    #[error("run token is bound to namespace {bound}, cannot act in {requested}")]
    WrongNamespace { bound: String, requested: String },
    #[error("access denied: {reason}")]
    Denied { reason: String },
}

#[cfg(test)]
mod tests {
    use crate::caller::*;

    #[test]
    fn dns_label_validation_rejects_invalid_names() {
        assert!(Namespace::parse("team-a").is_ok());
        assert!(Namespace::parse("Bad_Name").is_err());
        assert!(Namespace::parse("-leading").is_err());
        assert!(Namespace::parse("").is_err());
    }

    #[test]
    fn launcher_sanitizes_non_label_subjects_deterministically() {
        assert_eq!(Launcher::from_subject("alice").as_str(), "alice");
        let sanitized = Launcher::from_subject("oidc:alice@example.com");
        assert!(is_label_value(sanitized.as_str()));
        assert_eq!(sanitized, Launcher::from_subject("oidc:alice@example.com"));
    }
}
