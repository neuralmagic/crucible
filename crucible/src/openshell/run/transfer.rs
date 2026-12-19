use crate::openshell::run::error::OpenshellCliError;
use crate::openshell::sandbox;
use anyhow::{Context, Result};
use tokio::fs;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Run an `openshell` command (file upload/download, the transfers that stay on the CLI) as a
/// cancellable async child, bailing with its stderr on failure. Silent on success. `kill_on_drop`
/// + the `cancel` arm make it cancellable,
/// so a Ctrl-C mid-upload kills the child and surfaces an interrupt error.
#[tracing::instrument(name = "openshell_cli", skip_all, fields(label = label))]
pub(crate) async fn run_os(args: &[String], label: &str, cancel: &CancellationToken) -> Result<()> {
    let mut cmd = Command::new("openshell");
    cmd.args(args).kill_on_drop(true);
    tokio::select! {
        _ = cancel.cancelled() => Err(OpenshellCliError::Cancelled { label: label.to_owned() }.into()),
        out = cmd.output() => {
            let out = out.with_context(|| format!("exec `openshell {label}`"))?;
            if !out.status.success() {
                return Err(OpenshellCliError::Failed {
                    label: label.to_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                }
                .into());
            }
            Ok(())
        }
    }
}

/// Download into an empty sibling directory, then atomically publish the complete candidate.
/// This avoids tar hardlink collisions with pre-existing Cargo outputs and prevents a failed or
/// interrupted transfer from exposing a half-synchronized workspace to the judge.
pub(crate) async fn retrieve_workspace(
    sandbox_name: &str,
    remote: &str,
    workspace: &std::path::Path,
    cancel: &CancellationToken,
) -> Result<()> {
    let parent = workspace.parent().context("workspace has no parent")?;
    let mut last_error = None;
    for attempt in 1..=2 {
        let staged = tempfile::Builder::new()
            .prefix(".crucible-retrieval-")
            .tempdir_in(parent)
            .context("creating workspace retrieval staging directory")?;
        match run_os(
            &sandbox::download_args(sandbox_name, remote, &staged.path().to_string_lossy()),
            "workdir download",
            cancel,
        )
        .await
        {
            Ok(()) => {
                return publish_workspace(staged.path(), workspace, std::path::Path::new(remote))
                    .await
                    .map_err(|e| OpenshellCliError::WorkspaceRecovery {
                        sandbox: sandbox_name.to_string(),
                        detail: format!("atomic publication: {e:#}"),
                    })
                    .map_err(Into::into);
            }
            Err(e) => last_error = Some(format!("attempt {attempt}: {e:#}")),
        }
    }
    Err(OpenshellCliError::WorkspaceRecovery {
        sandbox: sandbox_name.to_string(),
        detail: last_error.unwrap_or_else(|| "download did not run".to_string()),
    }
    .into())
}

async fn publish_workspace(
    staged: &std::path::Path,
    workspace: &std::path::Path,
    sandbox: &std::path::Path,
) -> Result<()> {
    let parent = workspace.parent().context("workspace has no parent")?;
    let quarantine = tempfile::Builder::new()
        .prefix(".crucible-returned-git-")
        .tempdir_in(parent)
        .context("creating the returned repository quarantine")?;
    let (staged_owned, workspace_owned, sandbox_owned, held) = (
        staged.to_path_buf(),
        workspace.to_path_buf(),
        sandbox.to_path_buf(),
        quarantine.path().to_path_buf(),
    );
    let adoption = tokio::task::spawn_blocking(move || {
        crucible_vcs::adopt::adopt(
            &crucible_vcs::adopt::Trees {
                staged: &staged_owned,
                previous: &workspace_owned,
                published: &workspace_owned,
                sandbox: &sandbox_owned,
            },
            &held,
        )
    })
    .await
    .context("adopting the returned repositories")??;
    for item in &adoption.dropped {
        tracing::warn!(dropped = %item, "returned repository data not adopted");
        eprintln!("[crucible] not adopted from the sandbox: {item}");
    }
    let backup = parent.join(format!(
        ".crucible-replaced-{}",
        uuid::Uuid::now_v7().simple()
    ));
    fs::rename(workspace, &backup)
        .await
        .context("moving the previous workspace aside")?;
    if let Err(e) = fs::rename(staged, workspace).await {
        let rollback = match fs::rename(&backup, workspace).await {
            Ok(()) => tokio::task::spawn_blocking(move || adoption.undo())
                .await
                .context("returning the engine's repositories")
                .and_then(|undone| undone),
            Err(r) => Err(r.into()),
        };
        return Err(e).context(match rollback {
            Ok(()) => "publishing retrieved workspace (previous workspace restored)".to_string(),
            Err(r) => format!("publishing retrieved workspace; rollback also failed: {r:#}"),
        });
    }
    if let Err(e) = fs::remove_dir_all(&backup).await {
        tracing::warn!(path = %backup.display(), error = %e, "retrieved workspace published; old workspace cleanup deferred");
    }
    Ok(())
}

/// Write `content` to a `tempfile` guard (unique name, 0600 on unix, unlinked on drop), the
/// rendered cred / env / prompt / mcp-config staged for upload. `tempfile` is a blocking crate, so
/// the create+write runs on a blocking thread rather than stalling the runtime.
pub(crate) async fn write_temp(tag: &str, content: &str) -> Result<tempfile::NamedTempFile> {
    let tag = tag.to_owned();
    let content = content.to_owned();
    tokio::task::spawn_blocking(move || -> Result<tempfile::NamedTempFile> {
        use std::io::Write;
        let mut f = tempfile::Builder::new()
            .prefix(&format!("crucible-{tag}-"))
            .tempfile()
            .with_context(|| format!("creating {tag} temp file"))?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("writing {tag} temp file"))?;
        Ok(f)
    })
    .await
    .context("temp-file task panicked")?
}

#[cfg(test)]
mod tests {
    use crate::openshell::run::transfer::*;

    #[tokio::test]
    async fn staged_publication_replaces_a_colliding_cargo_hardlink_tree_atomically() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("candidate");
        let staged = root.path().join("staged");
        fs::create_dir_all(workspace.join("target/debug/build/pkg/out"))
            .await
            .unwrap();
        fs::create_dir_all(staged.join("target/debug/build/pkg/out"))
            .await
            .unwrap();
        let collision = "target/debug/build/pkg/out/build-script-build";
        fs::write(workspace.join(collision), b"stale host output")
            .await
            .unwrap();
        let staged_source = staged.join("target/debug/build/pkg/out/build-script-source");
        fs::write(&staged_source, b"paid candidate output")
            .await
            .unwrap();
        fs::hard_link(&staged_source, staged.join(collision))
            .await
            .unwrap();
        fs::write(staged.join("agent-edit.rs"), b"complete edit")
            .await
            .unwrap();

        publish_workspace(&staged, &workspace, std::path::Path::new("/sandbox/ws"))
            .await
            .unwrap();

        assert_eq!(
            fs::read(workspace.join(collision)).await.unwrap(),
            b"paid candidate output"
        );
        assert_eq!(
            fs::read(workspace.join("agent-edit.rs")).await.unwrap(),
            b"complete edit"
        );
        assert!(!staged.exists());
    }
}
