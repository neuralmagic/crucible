use std::process::Command;

pub(crate) fn external_socket() -> Option<String> {
    std::env::var("OPENSHELL_PODMAN_SOCKET")
        .ok()
        .filter(|socket| !socket.is_empty())
}

pub(crate) fn command() -> Command {
    let mut command = Command::new("podman");
    if let Some(socket) = external_socket() {
        command.env("CONTAINER_HOST", format!("unix://{socket}"));
        command.env_remove("CONTAINER_CONNECTION");
    }
    command
}
