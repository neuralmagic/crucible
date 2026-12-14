//! crucible, a propose→apply→measure→accept/reject→remember loop. An LLM agent proposes a
//! change to a reversibly-mutable world; a frozen judge measures it; the engine keeps or
//! discards by a generic rule and remembers the winners. A domain is a `crucible.toml`
//! manifest (see `docs/crucible-contract.md`), not engine code; `examples/counter` is the
//! litmus manifest.
//!
//! Thin driver, fat agent: each iteration hands the agent (Claude) a goal +
//! history + a toolbox, then independently runs the manifest's `measure` command and gates
//! keep/discard. The engine names nothing domain-specific; everything plugs in behind the
//! [`crucible::World`] + [`crucible::Judge`] traits, satisfied by the built-in command
//! batteries the manifest configures.
//!
//! Layout: this file is the entrypoint. [`args`] is the shared vocabulary ([`args::Args`],
//! [`args::Paths`], [`args::Prepared`]); [`cli`] parses the command line and dispatches it;
//! [`runloop`] holds the single orchestration loop; [`agent`] runs one turn; [`control`] steers a
//! running loop from outside; [`report`] is how the loop talks to a human or a log; [`scope`]
//! is the scoping pipeline. The loop talks only to a [`report::reporter::Reporter`], so one loop drives
//! multiple front-ends: [`report::console::ConsoleReporter`] for headless runs and the NDJSON
//! [`report::stream::SessionReporter`] for stdout/session-log runs. The choice is just `--ui`
//! (default: auto by TTY).
//!
//! The loop, [`scope`], and the loop-only parts of [`control`] and [`report`] build only with the
//! `autoresearch` feature; without it the binary is the playbook workflow engine.
//!
//! Operator ergonomics:
//!
//! - Ctrl+C never just dies: it stops cleanly after the current step and prints a summary. Headless offers a steer/quit prompt.
//! - Steering: drop guidance in STEER.md (or via the prompt) and it is injected into the next iteration's prompt, the lever for when the agent goes off the rails.

mod agent;
mod args;
mod cli;
mod control;
#[cfg(feature = "autoresearch")]
mod identity;
mod object_store;
mod process;
mod report;
#[cfg(feature = "autoresearch")]
mod runloop;
#[cfg(feature = "autoresearch")]
mod scope;
#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod testing;
pub(crate) use crucible_harness::stream_json;

#[cfg(feature = "autoresearch")]
use crucible::errors;
use crucible::{deploy, duration, exposure, flow, knobs, manifest, outputs, turn_trace};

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
    pub use crucible::plan::resume;
    #[cfg(feature = "autoresearch")]
    pub use crucible::plan::worktree;
    pub use crucible::plan::{
        INPUTS_ENV, INPUTS_FILE_ENV, STAGED_INPUTS, TASK_NAME_ENV, admission, attempt, exec,
        history, input_delivery, ir, machine, route, run, runner, setup, starlark, task_runner,
        term_img, workflow, workspace_runner,
    };
    #[cfg(any(test, feature = "autoresearch"))]
    pub use crucible::plan::{files, template};

    pub mod cli;
    pub mod desk;
    pub mod events;
    pub mod harness;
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
