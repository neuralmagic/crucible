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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum RemoteSetup {
    #[default]
    Existing,
    Clone,
}

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error(
        "Git setup requires an HTTP(S) remote URL without credentials, query parameters, or a fragment"
    )]
    InvalidUrl,
}

pub struct Setup<'a> {
    pub controller: &'a str,
    pub remote: &'a str,
    pub draft: &'a str,
    pub branch: &'a str,
}

impl RemoteSetup {
    pub fn commands(self, setup: Setup<'_>) -> Result<String, SetupError> {
        if setup.remote.trim().is_empty() {
            return Err(SetupError::InvalidUrl);
        }
        let remote = url::Url::parse(setup.remote)
            .or_else(|_| url::Url::parse(setup.controller).and_then(|base| base.join(setup.remote)))
            .map_err(|_| SetupError::InvalidUrl)?;
        if !matches!(remote.scheme(), "https" | "http")
            || remote.host_str().is_none()
            || !remote.username().is_empty()
            || remote.password().is_some()
            || remote.query().is_some()
            || remote.fragment().is_some()
        {
            return Err(SetupError::InvalidUrl);
        }
        let remote = shell_argument(remote.as_str());
        Ok(match self {
            Self::Existing => format!("git remote add crucible {remote} &&\ngit fetch crucible"),
            Self::Clone => format!(
                "git clone --origin crucible --branch {} -- \\\n  {remote} {}",
                shell_argument(setup.branch),
                shell_argument(&format!("./{}", setup.draft))
            ),
        })
    }
}

fn shell_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use crate::draft_versions::{RemoteSetup, Setup};

    #[test]
    fn remote_setup_resolves_controller_relative_urls_without_replacing_origin() {
        let commands = RemoteSetup::Existing
            .commands(Setup {
                controller: "https://controller.example.com",
                remote: "/git/drafts/report.git",
                draft: "report",
                branch: "main",
            })
            .expect("commands");
        assert_eq!(
            commands,
            "git remote add crucible 'https://controller.example.com/git/drafts/report.git' &&\ngit fetch crucible"
        );
    }

    #[test]
    fn copied_commands_refuse_credentials_and_non_http_remotes() {
        for remote in [
            "",
            "https://user:secret@example.com/draft.git",
            "https://example.com/draft.git?token=secret",
            "https://example.com/draft.git#secret",
            "file:///tmp/draft",
            "ssh://example.com/draft",
        ] {
            assert!(
                RemoteSetup::Clone
                    .commands(Setup {
                        controller: "https://controller.example.com",
                        remote,
                        draft: "report",
                        branch: "main",
                    })
                    .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn shell_arguments_keep_quotes_and_substitutions_literal() {
        let value = "feature/it's-$(exit 17)-`exit 19`-$HOME";
        let result = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "printf '%s' {}",
                crate::draft_versions::shell_argument(value)
            ))
            .output()
            .expect("shell");
        assert!(result.status.success());
        assert_eq!(String::from_utf8(result.stdout).expect("text"), value);
    }

    #[test]
    fn branch_names_are_encoded_as_a_single_query_value() {
        assert_eq!(
            crate::draft_versions::preview_path("hello-world", "feature/reporting&compare"),
            "/api/playbook-drafts/hello-world/preview?branch=feature%2Freporting%26compare"
        );
    }
}
