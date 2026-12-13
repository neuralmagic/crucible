use serde::Deserialize;

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct RemoteDraft {
    #[serde(default)]
    pub git_url: Option<String>,
    #[serde(default)]
    pub branches: Vec<Branch>,
    #[serde(default)]
    pub actions: Vec<crate::library::Permission>,
    #[serde(default)]
    pub retired_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Branch {
    pub name: String,
    pub commit_oid: String,
    pub is_default: bool,
    pub compiles: bool,
    pub diagnostics: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub remote: RemoteDraft,
    pub commit: Option<String>,
    pub diagnostics: Vec<String>,
}

pub fn short_commit(oid: &str) -> String {
    oid.chars().take(8).collect()
}

pub fn preview_path(id: &str, branch: &str) -> String {
    format!(
        "/api/playbook-drafts/{}/preview?branch={}",
        crux::client::encode(id),
        crux::client::encode(branch)
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn branch_names_are_encoded_as_a_single_query_value() {
        assert_eq!(
            crate::draft_versions::preview_path("hello-world", "feature/reporting&compare"),
            "/api/playbook-drafts/hello-world/preview?branch=feature%2Freporting%26compare"
        );
    }
}
