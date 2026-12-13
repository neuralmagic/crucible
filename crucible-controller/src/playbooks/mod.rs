//! Playbooks: the registry of runnable packs, their drafts and imports, what a pack declares
//! (exposure, agent substrate, params) and what this deployment can dispatch it onto.

pub(crate) mod api;
pub mod blueprints;
pub mod choices;
pub mod co_draft;
pub mod dispatch;
pub mod draft_git;
pub(crate) mod draft_git_store;
pub mod draft_history;
pub mod drafts;
pub mod exposure;
pub mod imports;
pub mod pack_migration;
pub mod pack_trees;
pub mod packs;
pub mod plan_graph;
pub mod preflight;
pub mod preview;
pub mod providers;
pub mod registry;
pub mod tags;
