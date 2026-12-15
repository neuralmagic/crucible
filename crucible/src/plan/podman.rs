use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use crucible_contract::command::CommandSpec;
use crucible_contract::execution::Execution;
use serde::Deserialize;

use crate::deadline::Deadline;
use crate::host_env::HostEnv;
use crate::plan::ir::{Task, TaskKind};
use crate::plan::output::{Captured, Finished, Output, run_echoed, run_redacted};

const INPUTS_PATH: &str = "/crucible-inputs.json";
const CPU_PERIOD: u64 = 1_000_000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("podman {operation} could not start: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "podman {operation} failed with exit {code}; check the Podman service, image, and workspace bind mount"
    )]
    Operation { operation: &'static str, code: i32 },
    #[error("podman {operation} exceeded its deadline")]
    OperationTimeout { operation: &'static str },
    #[error("podman info did not provide the required host capabilities")]
    Host(#[source] serde_json::Error),
    #[error("podman {operation} returned no result")]
    NoResult { operation: &'static str },
    #[error("container execution requires a command or evaluate task")]
    TaskKind,
    #[error("cannot resolve the container registry image: {0}")]
    Image(#[from] crucible_contract::execution::ImageError),
    #[error("Podman requires a UTF-8 workspace path without commas for its bind mount")]
    MountPath,
    #[error("execution.working_dir must resolve inside the mounted workspace")]
    Directory,
    #[error(
        "Podman cannot reserve scheduling requests; remove execution.resources.requests or use a backend with capacity admission"
    )]
    Requests,
    #[error(
        "execution.resources.limits.{resource} requires an available cgroup v2 {controller} controller on the Podman server"
    )]
    Controller {
        resource: &'static str,
        controller: &'static str,
    },
    #[error("execution.resources.limits.memory_mib is {mib}; Podman requires at least 6 MiB")]
    MemoryMinimum { mib: u32 },
    #[error(
        "container environment variable {name:?} cannot be represented in a Podman env file; use UTF-8 values without line breaks or NUL bytes"
    )]
    Environment { name: String },
    #[error("encoding the container entrypoint failed: {0}")]
    Entrypoint(serde_json::Error),
    #[error("container {name} could not be removed: {source}")]
    Cleanup {
        name: String,
        #[source]
        source: Box<Error>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Host {
    cgroup_version: String,
    #[serde(default)]
    cgroup_controllers: Option<Vec<String>>,
    security: Security,
}

#[derive(Deserialize)]
struct Security {
    rootless: bool,
}

pub(crate) struct Invocation<'a> {
    pub task: &'a Task,
    pub workspace: &'a Path,
    pub working_dir: &'a Path,
    pub process: &'a Command,
    pub env: &'a HostEnv,
    pub inputs_file: &'a Path,
    pub named_inputs: Option<&'a Path>,
    pub deadline: Option<Deadline>,
}

struct Container {
    name: String,
    cleanup: bool,
}

impl Container {
    fn new() -> Self {
        Self {
            name: format!("crucible-task-{}", uuid::Uuid::now_v7()),
            cleanup: false,
        }
    }

    fn remove(&mut self) -> Result<(), Error> {
        if !self.cleanup {
            return Ok(());
        }
        self.cleanup = false;
        let mut command = crate::podman::command();
        command.args(["rm", "--force", "--ignore", "--time", "0", &self.name]);
        control(
            &mut command,
            "remove",
            Deadline::fixed(Instant::now(), Duration::from_secs(10)),
        )
        .map_err(|source| Error::Cleanup {
            name: self.name.clone(),
            source: Box::new(source),
        })?;
        Ok(())
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if self.cleanup
            && let Err(error) = self.remove()
        {
            tracing::warn!(container = %self.name, reason = %error, "container cleanup failed");
        }
    }
}

fn check_deadline(deadline: Option<&Deadline>, operation: &'static str) -> Result<(), Error> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline.at()) {
        return Err(Error::OperationTimeout { operation });
    }
    Ok(())
}

fn control(
    command: &mut Command,
    operation: &'static str,
    deadline: Option<Deadline>,
) -> Result<Captured, Error> {
    let deadline = deadline.or_else(|| Deadline::fixed(Instant::now(), Duration::from_secs(60)));
    check_deadline(deadline.as_ref(), operation)?;
    match run_echoed(command, deadline, "podman", std::io::sink(), |_| {})
        .map_err(|source| Error::Io { operation, source })?
    {
        Finished::Killed(_) => Err(Error::OperationTimeout { operation }),
        Finished::Exited(output) if output.status.success() => Ok(output),
        Finished::Exited(output) => Err(Error::Operation {
            operation,
            code: output.status.code().unwrap_or(-1),
        }),
    }
}

fn host(deadline: Option<Deadline>) -> Result<Host, Error> {
    let mut command = crate::podman::command();
    command.args(["info", "--format", "{{json .Host}}"]);
    let output = control(&mut command, "info", deadline)?;
    let result = output
        .result_line
        .ok_or(Error::NoResult { operation: "info" })?;
    serde_json::from_str(&result).map_err(Error::Host)
}

fn resources(command: &mut Command, execution: &Execution, host: &Host) -> Result<(), Error> {
    let Some(resources) = execution.resources() else {
        return Ok(());
    };
    if resources.requests().cpu_millis.is_some() || resources.requests().memory_mib.is_some() {
        return Err(Error::Requests);
    }
    let limits = resources.limits();
    for (present, resource, controller) in [
        (limits.cpu_millis.is_some(), "cpu_millis", "cpu"),
        (limits.memory_mib.is_some(), "memory_mib", "memory"),
    ] {
        if present
            && (host.cgroup_version != "v2"
                || !host
                    .cgroup_controllers
                    .iter()
                    .flatten()
                    .any(|name| name == controller))
        {
            return Err(Error::Controller {
                resource,
                controller,
            });
        }
    }
    if let Some(cpu) = limits.cpu_millis {
        command.arg(format!("--cpu-period={CPU_PERIOD}"));
        command.arg(format!(
            "--cpu-quota={}",
            u64::from(cpu.get()) * (CPU_PERIOD / 1000)
        ));
    }
    if let Some(memory) = limits.memory_mib {
        if memory.get() < 6 {
            return Err(Error::MemoryMinimum { mib: memory.get() });
        }
        let bytes = u64::from(memory.get()) * 1024 * 1024;
        command.arg(format!("--memory={bytes}"));
        command.arg(format!("--memory-swap={bytes}"));
    }
    Ok(())
}

struct Environment {
    file: tempfile::NamedTempFile,
    redactor: crucible_harness::redact::Redactor,
}

fn environment(invocation: &Invocation<'_>) -> Result<Environment, Error> {
    let mut values = invocation.env.container_values(invocation.process);
    if let Some(directory) = invocation.named_inputs {
        values.remove(std::ffi::OsStr::new(crate::plan::INPUTS_FILE_ENV));
        values.remove(std::ffi::OsStr::new(crate::plan::INPUTS_ENV));
        let name = directory.file_name().ok_or_else(|| Error::Io {
            operation: "resolve named inputs",
            source: std::io::Error::other("missing input directory name"),
        })?;
        values.insert(
            crate::plan::input_delivery::ENV.into(),
            Path::new("/workspace").join(name).into_os_string(),
        );
    } else {
        values.insert(crate::plan::INPUTS_FILE_ENV.into(), INPUTS_PATH.into());
    }
    let mut file = tempfile::Builder::new()
        .prefix("crucible-podman-env-")
        .tempfile()
        .map_err(|source| Error::Io {
            operation: "prepare environment",
            source,
        })?;
    let redactor = crucible_harness::redact::Redactor::default();
    for (name, value) in values {
        let refused = || Error::Environment {
            name: name.to_string_lossy().into_owned(),
        };
        let name = name.to_str().ok_or_else(refused)?;
        let value = value.to_str().ok_or_else(refused)?;
        if crate::host_env::EnvName::try_from(name.to_owned()).is_err()
            || value.contains(['\n', '\r', '\0'])
        {
            return Err(refused());
        }
        if !crate::host_env::BASE.contains(&name)
            && ![
                crate::plan::TASK_NAME_ENV,
                crate::plan::INPUTS_ENV,
                crate::plan::INPUTS_FILE_ENV,
                crate::plan::input_delivery::ENV,
            ]
            .contains(&name)
        {
            redactor.add(value);
        }
        writeln!(file, "{name}={value}").map_err(|source| Error::Io {
            operation: "write environment",
            source,
        })?;
    }
    Ok(Environment { file, redactor })
}

pub(crate) fn run(
    invocation: Invocation<'_>,
    record: impl FnMut(Output),
) -> Result<Finished, Error> {
    let mut container = Container::new();
    let result = execute(&mut container, &invocation, record);
    container.remove()?;
    if let Some(deadline) = invocation.deadline
        && Instant::now() >= deadline.at()
        && matches!(result, Err(Error::OperationTimeout { .. }))
    {
        return Ok(Finished::Killed(deadline));
    }
    result
}

fn execute(
    container: &mut Container,
    invocation: &Invocation<'_>,
    record: impl FnMut(Output),
) -> Result<Finished, Error> {
    let Some(execution @ Execution::Container { image, .. }) = &invocation.task.execution else {
        return Err(Error::TaskKind);
    };
    let spec = match &invocation.task.task {
        TaskKind::Command { command } | TaskKind::Evaluate { command, .. } => command,
        _ => return Err(Error::TaskKind),
    };
    let workspace = invocation
        .workspace
        .canonicalize()
        .map_err(|source| Error::Io {
            operation: "resolve workspace",
            source,
        })?;
    let directory = invocation
        .working_dir
        .canonicalize()
        .map_err(|source| Error::Io {
            operation: "resolve working directory",
            source,
        })?;
    let relative = directory
        .strip_prefix(&workspace)
        .map_err(|_| Error::Directory)?;
    let source = workspace
        .to_str()
        .filter(|value| !value.contains([',', '\n', '\r']))
        .ok_or(Error::MountPath)?;
    let host = host(invocation.deadline.clone())?;
    let mut create = crate::podman::command();
    create.args([
        "create",
        "--name",
        &container.name,
        "--rm",
        "--pull=missing",
        "--log-driver=none",
        "--image-volume=ignore",
        "--network=bridge",
        "--cgroups=enabled",
        "--cap-drop=all",
        "--security-opt=no-new-privileges",
        "--label=crucible.task=true",
    ]);
    if host.security.rootless {
        create.arg("--userns=keep-id");
    }
    create.arg(format!(
        "--user={}:{}",
        nix::unistd::geteuid(),
        nix::unistd::getegid()
    ));
    create.args([
        "--mount",
        &format!("type=bind,src={source},target=/workspace,relabel=shared"),
    ]);
    if let Some(directory) = invocation.named_inputs {
        let name = directory
            .file_name()
            .ok_or_else(|| Error::Io {
                operation: "mount named inputs",
                source: std::io::Error::other("missing input directory name"),
            })?
            .to_string_lossy();
        create.args([
            "--mount",
            &format!(
                "type=bind,src={source}/{name},target=/workspace/{name},readonly,relabel=shared"
            ),
        ]);
    }
    create
        .arg("--workdir")
        .arg(Path::new("/workspace").join(relative));
    resources(&mut create, execution, &host)?;
    if let Some(at) = invocation.deadline.as_ref().and_then(Deadline::fixed_at) {
        let remaining = at.saturating_duration_since(Instant::now());
        create.arg(format!(
            "--timeout={}",
            remaining.as_secs().saturating_add(1)
        ));
    }
    let env = environment(invocation)?;
    create.arg("--env-file").arg(env.file.path());
    let executable = match spec {
        CommandSpec::Shell(_) => "sh",
        CommandSpec::Exec(exec) => exec.executable(),
    };
    let entrypoint = serde_json::to_string(&[executable]).map_err(Error::Entrypoint)?;
    create
        .arg("--entrypoint")
        .arg(entrypoint)
        .arg(format!("docker://{}", image.registry_reference()?));
    match spec {
        CommandSpec::Shell(script) => {
            create.args(["-c", script]);
        }
        CommandSpec::Exec(exec) => {
            create.args(exec.args());
        }
    }
    container.cleanup = true;
    control(&mut create, "create", invocation.deadline.clone())?;
    drop(env.file);
    if invocation.named_inputs.is_none() {
        let mut copy = crate::podman::command();
        copy.arg("cp")
            .arg(invocation.inputs_file)
            .arg(format!("{}:{INPUTS_PATH}", container.name));
        control(&mut copy, "copy inputs", invocation.deadline.clone())?;
    }
    let mut start = crate::podman::command();
    start.args(["start", "--attach", "--sig-proxy=true", &container.name]);
    check_deadline(invocation.deadline.as_ref(), "start")?;
    run_redacted(
        &mut start,
        invocation.deadline.clone(),
        &invocation.task.name.0,
        std::io::stderr(),
        record,
        &env.redactor,
    )
    .map_err(|source| Error::Io {
        operation: "start",
        source,
    })
}

#[cfg(test)]
mod tests {
    use crate::plan::podman::{Error, control};

    #[test]
    fn expired_control_deadlines_never_spawn_the_command() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started");
        let mut command = std::process::Command::new("touch");
        command.arg(&marker);
        assert!(matches!(
            control(
                &mut command,
                "start",
                crate::deadline::Deadline::fixed(
                    std::time::Instant::now(),
                    std::time::Duration::ZERO
                )
            ),
            Err(Error::OperationTimeout { operation: "start" })
        ));
        assert!(!marker.exists());
    }
}
