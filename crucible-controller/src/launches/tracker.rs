//! Tracker-agnostic issue-tracker types: the normalized issue/hit shapes. Tracker-specific code (Jira REST, GitHub REST) maps its native
//! payloads onto these; nothing here assumes a specific tracker, instance URL, or project naming.
//!
//! Issues are named by a tracker-local `id` (`PROJ-123`, `owner/repo#42`), which each tracker maps
//! to the namespaced `issues.key` form that [`crate::issues::model::InputKind::from_parts`] parses back.

use crate::wire_enum::wire_enum;

/// A search hit: enough to decide "changed since last sweep", hydrated lazily via a full issue
/// fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerHit {
    pub(crate) id: String,
    /// The sweep's next watermark is the max of these.
    pub(crate) updated_at: String,
}

/// Why a tracker rejected a watch query before it was stored. These are validation failures with
/// a reader at the API boundary, so each variant owns the message shown in the 422 response.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TrackerQueryError {
    #[error("watch query is empty")]
    Empty,
    #[error("watch query must not contain ORDER BY (ordering is fixed to `updated ASC`)")]
    OwnOrdering,
}

/// Which tracker a watch sweeps. One entry per tracker the controller can be configured against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, strum::EnumIter)]
pub(crate) enum TrackerKind {
    Jira,
}

wire_enum!(TrackerKind, "tracker", both, {
    TrackerKind::Jira => "jira",
});
