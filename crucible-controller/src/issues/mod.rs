//! Issues: a tracked repository's issues from triage through the reconcile sweep. Polling and
//! the GitHub client, the ranker that assigns a tier, the engine actions a sweep dispatches, the
//! approval gates it waits on, and the comparison, journey and refine-trail views over the ledger.

pub(crate) mod api;
pub mod model;
pub mod reconcile;
pub mod repo_ref;
pub mod store;
pub mod transitions;
