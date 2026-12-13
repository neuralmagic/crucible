//! The playbook slice's HTTP handlers, mounted by [`crate::api`].

pub(crate) mod admission;
pub(crate) mod blueprints;
pub(crate) mod drafts;
pub(crate) mod git_http;
pub(crate) mod images;
pub(crate) mod import;
pub(crate) mod providers;
pub(crate) mod registry;
pub(crate) mod saver;
pub(crate) mod tags;
