use std::path::Path;
use std::process::Command;

#[derive(Debug, thiserror::Error)]
pub(crate) enum GitError {
    #[error(
        "draft Git URL must use HTTP(S) without credentials, or a local file URL without a token"
    )]
    InvalidRemote,
    #[error("{0} already contains a non-Git working copy; move it aside before cloning")]
    ExistingCopy(std::path::PathBuf),
    #[error("Pull refused: commit or move aside local changes first")]
    Dirty,
    #[error(
        "Pull refused: local commits differ from the controller; push or reconcile them in your editor"
    )]
    Diverged,
    #[error("Git operation refused: check out a branch before saving or pulling")]
    Detached,
    #[error("running git {operation}: {source}")]
    Spawn {
        operation: String,
        source: std::io::Error,
    },
    #[error(
        "git {operation} failed ({status}); check your Git identity and repository in your editor"
    )]
    Failed {
        operation: String,
        status: std::process::ExitStatus,
    },
    #[error("git {0} returned non-UTF-8 output")]
    Encoding(String),
    #[error("{0}; local commits are preserved; reconcile remote changes before retrying")]
    Push(Box<GitError>),
}

pub(crate) struct Saved {
    pub branch: String,
    pub oid: String,
}

pub(crate) struct Remote<'a> {
    url: &'a str,
    token: Option<&'a str>,
}

impl<'a> Remote<'a> {
    pub(crate) fn new(url: &'a str, token: Option<&'a str>) -> Result<Self, GitError> {
        let parsed = url::Url::parse(url).map_err(|_| GitError::InvalidRemote)?;
        if !matches!(parsed.scheme(), "https" | "http" | "file")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || (parsed.scheme() == "file" && token.is_some())
        {
            return Err(GitError::InvalidRemote);
        }
        Ok(Self { url, token })
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Result<String, GitError> {
        let mut command = command(dir);
        command
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", format!("http.{}.extraHeader", self.url))
            .env(
                "GIT_CONFIG_VALUE_0",
                self.token
                    .map(|token| format!("Authorization: Bearer {token}"))
                    .unwrap_or_default(),
            )
            .env("GIT_CONFIG_KEY_1", "http.followRedirects")
            .env("GIT_CONFIG_VALUE_1", "false");
        output(command, args)
    }

    pub(crate) fn pull(&self, root: &Path, dir: &Path, name: &str) -> Result<(), GitError> {
        if !dir.exists() {
            self.run(root, &["clone", "--", self.url, name])?;
            return Ok(());
        }
        if !dir.join(".git").exists() {
            return Err(GitError::ExistingCopy(dir.to_path_buf()));
        }
        if !local(dir, &["status", "--porcelain", "--untracked-files=all"])?
            .trim()
            .is_empty()
        {
            return Err(GitError::Dirty);
        }
        let branch = branch(dir)?;
        let reference = format!("refs/heads/{branch}");
        self.run(dir, &["fetch", "--", self.url, &reference])?;
        local(dir, &["merge-base", "--is-ancestor", "HEAD", "FETCH_HEAD"])
            .map_err(|_| GitError::Diverged)?;
        local(
            dir,
            &["merge", "--ff-only", "--no-overwrite-ignore", "FETCH_HEAD"],
        )?;
        Ok(())
    }

    pub(crate) fn save(&self, dir: &Path, message: Option<&str>) -> Result<Saved, GitError> {
        let branch = branch(dir)?;
        if !local(dir, &["status", "--porcelain", "--untracked-files=all"])?
            .trim()
            .is_empty()
        {
            local(dir, &["add", "--all"])?;
            local(
                dir,
                &[
                    "commit",
                    "-m",
                    message
                        .map(str::trim)
                        .filter(|m| !m.is_empty())
                        .unwrap_or("Save draft"),
                ],
            )?;
        }
        let oid = local(dir, &["rev-parse", "HEAD"])?.trim().to_owned();
        let reference = format!("{oid}:refs/heads/{branch}");
        self.run(dir, &["push", "--", self.url, &reference])
            .map_err(|error| GitError::Push(Box::new(error)))?;
        Ok(Saved { branch, oid })
    }
}

fn command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command.env("GIT_TERMINAL_PROMPT", "0");
    command
}

fn output(mut command: Command, args: &[&str]) -> Result<String, GitError> {
    let operation = args.first().copied().unwrap_or("operation");
    let output = command
        .args(args)
        .output()
        .map_err(|source| GitError::Spawn {
            operation: operation.to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(GitError::Failed {
            operation: operation.to_owned(),
            status: output.status,
        });
    }
    String::from_utf8(output.stdout).map_err(|_| GitError::Encoding(operation.to_owned()))
}

pub(crate) fn local(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    output(command(dir), args)
}

pub(crate) fn committed_digest(dir: &Path, oid: &str) -> Result<String, String> {
    let paths = local(dir, &["ls-tree", "-rz", "--name-only", oid.trim()])
        .map_err(|error| error.to_string())?;
    let mut files = std::collections::BTreeMap::new();
    for path in paths.split('\0').filter(|path| !path.is_empty()) {
        let file = local(dir, &["show", &format!("{}:{path}", oid.trim())])
            .map_err(|error| error.to_string())?;
        files.insert(
            path.parse()
                .map_err(|error| format!("reading committed pack path: {error}"))?,
            file.into_bytes(),
        );
    }
    crucible_contract::pack_tree::PackTree::new(files)
        .map(|tree| tree.digest().to_string())
        .map_err(|error| format!("reading committed pack: {error}"))
}

fn branch(dir: &Path) -> Result<String, GitError> {
    let branch = local(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .map_err(|_| GitError::Detached)?;
    Ok(branch.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use crate::draft::git::{Remote, local};
    use std::path::Path;

    fn seed(root: &Path) -> String {
        local(
            root,
            &["init", "--bare", "--initial-branch=main", "remote.git"],
        )
        .unwrap();
        local(root, &["clone", "remote.git", "seed"]).unwrap();
        let seed = root.join("seed");
        identity(&seed);
        std::fs::write(seed.join("README.md"), "original").unwrap();
        local(&seed, &["add", "."]).unwrap();
        local(&seed, &["commit", "-m", "Initial pack"]).unwrap();
        local(&seed, &["push", "origin", "main"]).unwrap();
        url::Url::from_directory_path(root.join("remote.git"))
            .unwrap()
            .to_string()
    }

    fn identity(dir: &Path) {
        local(dir, &["config", "user.name", "Draft test"]).unwrap();
        local(dir, &["config", "user.email", "draft@example.com"]).unwrap();
    }

    #[test]
    fn pulling_preserves_edited_untracked_and_unpushed_work() {
        let root = tempfile::tempdir().unwrap();
        let url = seed(root.path());
        let remote = Remote::new(&url, None).unwrap();
        let dir = root.path().join("working");
        remote.pull(root.path(), &dir, "working").unwrap();
        identity(&dir);
        std::fs::write(dir.join("README.md"), "my edits").unwrap();
        assert!(
            remote
                .pull(root.path(), &dir, "working")
                .unwrap_err()
                .to_string()
                .contains("local changes")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("README.md")).unwrap(),
            "my edits"
        );
        local(&dir, &["restore", "README.md"]).unwrap();
        std::fs::write(dir.join("notes.md"), "untracked").unwrap();
        assert!(remote.pull(root.path(), &dir, "working").is_err());
        local(&dir, &["add", "."]).unwrap();
        local(&dir, &["commit", "-m", "Local work"]).unwrap();
        let head = local(&dir, &["rev-parse", "HEAD"]).unwrap();
        assert!(
            remote
                .pull(root.path(), &dir, "working")
                .unwrap_err()
                .to_string()
                .contains("local commits")
        );
        assert_eq!(local(&dir, &["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(
            std::fs::read_to_string(dir.join("notes.md")).unwrap(),
            "untracked"
        );
    }

    #[test]
    fn saving_a_feature_branch_leaves_main_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let url = seed(root.path());
        let remote = Remote::new(&url, None).unwrap();
        let dir = root.path().join("working");
        remote.pull(root.path(), &dir, "working").unwrap();
        identity(&dir);
        let main = local(&dir, &["rev-parse", "HEAD"]).unwrap();
        local(&dir, &["switch", "-c", "feature/test"]).unwrap();
        std::fs::write(dir.join("README.md"), "feature").unwrap();
        assert_eq!(
            remote.save(&dir, Some("Feature work")).unwrap().branch,
            "feature/test"
        );
        let bare = root.path().join("remote.git");
        assert_eq!(local(&bare, &["rev-parse", "main"]).unwrap(), main);
        assert_eq!(
            local(&bare, &["show", "feature/test:README.md"]).unwrap(),
            "feature"
        );
        remote.pull(root.path(), &dir, "working").unwrap();
    }

    #[test]
    fn cloning_refuses_to_replace_a_legacy_working_copy() {
        let root = tempfile::tempdir().unwrap();
        let url = seed(root.path());
        let dir = root.path().join("working");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("notes.md"), "keep").unwrap();
        assert!(
            Remote::new(&url, None)
                .unwrap()
                .pull(root.path(), &dir, "working")
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("notes.md")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn pulling_preserves_ignored_files_that_the_remote_starts_tracking() {
        let root = tempfile::tempdir().unwrap();
        let url = seed(root.path());
        let remote = Remote::new(&url, None).unwrap();
        let dir = root.path().join("working");
        remote.pull(root.path(), &dir, "working").unwrap();
        std::fs::write(dir.join(".git/info/exclude"), "notes.md\n").unwrap();
        std::fs::write(dir.join("notes.md"), "local notes").unwrap();
        let seed = root.path().join("seed");
        std::fs::write(seed.join("notes.md"), "remote notes").unwrap();
        local(&seed, &["add", "."]).unwrap();
        local(&seed, &["commit", "-m", "Add notes"]).unwrap();
        local(&seed, &["push", "origin", "main"]).unwrap();
        assert!(remote.pull(root.path(), &dir, "working").is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("notes.md")).unwrap(),
            "local notes"
        );
    }
}
