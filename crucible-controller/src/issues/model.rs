//! The issue slice's row and query types.

use crate::model::{ParkedBy, Status};

/// The source an issue came from, persisted via `issues.input_kind` plus the existing
/// `key`/`repo` columns. `Unknown` is the inert fallback for a tag this binary doesn't
/// recognize, so an unfamiliar row degrades instead of failing the read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputKind {
    /// `key` = `"playbook:{playbook}:{uuidv7}"`, one launch of a registered playbook pack. Its
    /// param values and launcher ceilings live on a `playbook_launches` row, re-read by key at
    /// dispatch — the pack already exists, so the row never runs a scope turn.
    Playbook { playbook: String, launch: String },
    /// Inert: never fetched, never published. A row whose tag this binary doesn't recognize (or
    /// whose key didn't parse for its own tag) degrades to this instead of failing the read.
    Unknown { tag: String },
}

impl InputKind {
    #[cfg(test)]
    /// The DB discriminant vocabulary. Stable strings, never renamed — the tests pin these
    /// spellings against the serialized DTO `type` field.
    pub(crate) fn tag(&self) -> &str {
        match self {
            InputKind::Playbook { .. } => "playbook",
            InputKind::Unknown { tag } => tag,
        }
    }

    /// Reconstruct from the stored tag + key. NEVER errors — an unparseable github key or an
    /// unknown tag becomes `Unknown`, so a single bad (or forward-rolled) row can't bail the sweep.
    pub(crate) fn from_parts(tag: &str, key: &str) -> Self {
        match tag {
            "playbook" => match split_playbook_key(key) {
                Some((playbook, launch)) => InputKind::Playbook { playbook, launch },
                None => InputKind::Unknown {
                    tag: tag.to_string(),
                },
            },
            other => InputKind::Unknown {
                tag: other.to_string(),
            },
        }
    }
}

/// Split `playbook:{playbook}:{uuidv7}` into its registry id and launch id. Registry ids are
/// validated lowercase slugs ([`crate::playbooks::registry::validate_id`]), so neither half can carry the
/// delimiter. `None` on anything that doesn't parse — [`InputKind::from_parts`] folds that into
/// `Unknown` rather than erroring.
fn split_playbook_key(key: &str) -> Option<(String, String)> {
    let rest = key.strip_prefix("playbook:")?;
    let (playbook, launch) = rest.split_once(':')?;
    if playbook.is_empty() || launch.is_empty() {
        return None;
    }
    Some((playbook.to_string(), launch.to_string()))
}

/// One `issues` row, decoded into strong types (`status`, `parked_by`).
#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    pub(crate) key: String,
    pub(crate) repo: String,
    /// The source this issue came from (`issues.input_kind`), decoded via [`InputKind::from_parts`].
    pub(crate) kind: InputKind,
    pub status: Status,
    pub(crate) parked_reason: Option<String>,
    pub(crate) parked_by: Option<ParkedBy>,
    pub(crate) updated_at: String,
    /// The cluster every pod this issue dispatches must land on (migration 0025), chosen at launch
    /// from the set the launcher was authorized for. `None` = the controller's configured default,
    /// resolved at each dispatch.
    pub(crate) dispatch_target: Option<String>,
    /// The model provider every dispatch of this issue runs against (migration 0029), pinned at
    /// launch. `None` = whatever [`crate::playbooks::providers::resolve_dispatch`] answers at dispatch time,
    /// which with an empty registry is nothing at all.
    pub(crate) agent_provider: Option<String>,
    /// The model to ask that provider for; `None` takes the provider's own default. Never set
    /// without `agent_provider`.
    pub(crate) agent_model: Option<String>,
}

impl Issue {}

#[derive(Debug, Clone)]
pub struct NewIssue {
    pub key: String,
    pub repo: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_kind_unparseable_playbook_key_falls_back_to_unknown() {
        for bad_key in [
            "playbook:",
            "playbook:survey",
            "playbook:survey:",
            "playbook::0199c0de",
            "survey:0199c0de",
            "",
        ] {
            assert_eq!(
                InputKind::from_parts("playbook", bad_key),
                InputKind::Unknown {
                    tag: "playbook".to_string()
                },
                "{bad_key:?} should degrade to Unknown"
            );
        }
    }

    #[test]
    fn input_kind_unparseable_jira_key_falls_back_to_unknown() {
        for bad_key in [
            "jira:",
            "jira:example",
            "jira:example:",
            "jira::ACME-1",
            "jira:example:ACME-",
            "jira:example:ACME-x",
            "jira:example:noproject",
            "not-jira-prefixed",
        ] {
            let kind = InputKind::from_parts("jira", bad_key);
            assert_eq!(
                kind,
                InputKind::Unknown {
                    tag: "jira".to_string()
                },
                "{bad_key} must degrade to Unknown, never error"
            );
        }
    }

    #[test]
    fn input_kind_unparseable_scenario_key_falls_back_to_unknown() {
        for bad_key in ["scenario:", "not-scenario-prefixed"] {
            let kind = InputKind::from_parts("scenario", bad_key);
            assert_eq!(
                kind,
                InputKind::Unknown {
                    tag: "scenario".to_string()
                }
            );
        }
    }
}
