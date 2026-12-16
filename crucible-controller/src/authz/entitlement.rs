//! Lanes a caller is entitled to see and use. Each lane is one platform resource and holding it is
//! one action, `<lane>:access`, so who holds a lane is whatever the active policy set says: the
//! shipped default grants platform administrators and operators, and a rule over `group:`,
//! `user:` or `team:` tags grants anyone else.

use crate::api::state::ApiState;
use crate::authz::Caller;
use crate::authz::action::ResourceType;
use crate::authz::decision::Resource;

/// A lane the caller may use, as `/api/whoami` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Entitlement {
    Autoresearch,
}

/// The autoresearch lane, as the policy decides on it.
pub fn autoresearch_lane() -> Resource {
    Resource::platform(ResourceType::Autoresearch, "autoresearch")
}

/// A build without the autoresearch lane entitles nobody to it.
pub fn autoresearch(_state: &ApiState, _caller: &Caller) -> bool {
    false
}

/// Every lane `caller` is entitled to.
pub fn of(state: &ApiState, caller: &Caller) -> Vec<Entitlement> {
    let mut held = Vec::new();
    if autoresearch(state, caller) {
        held.push(Entitlement::Autoresearch);
    }
    held
}
