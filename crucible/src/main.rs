//! crucible, the playbook workflow engine. A domain is a `crucible.toml` manifest plus a Starlark
//! workflow (see `docs/crucible-contract.md`); the engine compiles the workflow to a task graph
//! and runs its agent, command and evaluate tasks.
//!
//! Layout: this file is the entrypoint. [`args`] is the shared vocabulary ([`args::Args`],
//! [`args::Paths`], [`args::Prepared`]); [`cli`] parses the command line and dispatches it;
//! [`agent`] runs one turn; [`control`] steers a running run from outside; [`report`] is how a
//! run talks to a human or a log.

mod agent;
mod args;
mod cli;
mod control;
mod object_store;
mod process;
mod report;
mod substrate;
#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod testing;
pub(crate) use crucible_harness::stream_json;

use crucible::{deploy, duration, exposure, knobs, manifest, outputs, turn_trace};

/// The OpenShell turn runtime. The gateway client and the egress policy are library code (the
/// deploy renderer needs their constants); the per-turn flow, provider, and sandbox helpers run
/// only here.
mod openshell {
    pub use crucible::openshell::{buildit, gateway, grpc, policy};

    pub mod agent_servers;
    pub mod git;
    pub mod interactive;
    pub mod jira;
    pub mod mcp_skills;
    pub mod provider;
    pub mod run;
    pub mod sandbox;
}

/// The plan runtime: the CLI and the agent-harness task runner over the library's plan IR,
/// compiler, and executor.
mod plan {
    #[cfg(test)]
    pub use crucible::plan::files;
    #[cfg(test)]
    pub use crucible::plan::resume;
    pub use crucible::plan::{
        INPUTS_ENV, INPUTS_FILE_ENV, STAGED_INPUTS, TASK_NAME_ENV, admission, attempt, exec,
        history, input_delivery, ir, machine, rerun, route, run, runner, setup, starlark,
        task_runner, term_img, workspace_runner, workspace_state,
    };

    pub mod cli;
    pub mod desk;
    pub mod events;
    pub mod harness;
    pub mod raster;
    pub mod task_tokens;
    pub mod transcript;
    pub mod turn_log;
}

use clap::Parser;

fn main() -> std::process::ExitCode {
    match cli::run::dispatch(cli::Cli::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:?}");
            std::process::ExitCode::from(
                if error.is::<plan::cli::NoValidVerdict>() || error.is::<cli::setup::EndedAtSetup>()
                {
                    crucible::plan::INVALID_VERDICT_EXIT
                } else {
                    1
                },
            )
        }
    }
}
