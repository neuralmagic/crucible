pub use crucible_contract::execution::{ContainerImage, Execution, ImageError};

use crate::plan::ir::task::Task;

#[derive(Debug, thiserror::Error)]
pub enum ExecutionRefused {
    #[error(
        "task {task:?} requires scheduling requests that Podman cannot reserve; use limits or a backend with capacity admission"
    )]
    Reservation { task: String },
    #[error(
        "task {task:?} requires the {service} bridge, which container execution cannot provide"
    )]
    Service { task: String, service: &'static str },
    #[error(
        "task {task:?} requires CPU or memory resources that {runner} cannot enforce; declared requests and limits must not be ignored"
    )]
    Resources { task: String, runner: &'static str },
    #[error("task {task:?} cannot resolve execution.working_dir {directory:?}: {source}")]
    Directory {
        task: String,
        directory: String,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "task {task:?} refuses execution.working_dir {directory:?}: it must resolve to a directory inside the task workspace"
    )]
    OutsideWorkspace { task: String, directory: String },
}

pub fn require_local(task: &Task, runner: &'static str) -> Result<(), ExecutionRefused> {
    match &task.execution {
        Some(Execution::Container {
            resources: Some(resources),
            ..
        }) if resources.requests().cpu_millis.is_some()
            || resources.requests().memory_mib.is_some() =>
        {
            Err(ExecutionRefused::Reservation {
                task: task.name.0.clone(),
            })
        }
        Some(Execution::Process {
            resources: Some(_), ..
        }) => Err(ExecutionRefused::Resources {
            task: task.name.0.clone(),
            runner,
        }),
        Some(Execution::Process { .. } | Execution::Container { .. }) | None => Ok(()),
    }
}

pub fn working_directory(
    task: &Task,
    workspace: &std::path::Path,
) -> Result<std::path::PathBuf, ExecutionRefused> {
    let Some(directory) = task.execution.as_ref().and_then(Execution::working_dir) else {
        return Ok(workspace.to_owned());
    };
    let failure = |source| ExecutionRefused::Directory {
        task: task.name.0.clone(),
        directory: directory.as_str().to_owned(),
        source,
    };
    let root = workspace.canonicalize().map_err(failure)?;
    let resolved = root
        .join(directory.as_str())
        .canonicalize()
        .map_err(failure)?;
    if !resolved.starts_with(&root) || !resolved.is_dir() {
        return Err(ExecutionRefused::OutsideWorkspace {
            task: task.name.0.clone(),
            directory: directory.as_str().to_owned(),
        });
    }
    Ok(resolved)
}
