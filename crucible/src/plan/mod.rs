//! A plan is a versioned DAG of tasks; a deterministic executor runs it.
//!
//! Plans are currently built from engine templates or loaded from human/pack-authored TOML
//! and JSON. `validate` checks the supported version and graph structure before execution.
pub mod admission;
pub mod admitted;
pub mod attempt;
pub mod authoring;
pub mod call_run;
pub mod confine;
pub mod decide;
pub mod decision_api;
pub mod deps;
pub mod diag;
pub mod exec;
pub mod files;
pub mod git_memory;
pub mod history;
pub mod input_delivery;
pub mod ir;
pub mod machine;
pub mod options;
pub mod output;
pub mod param;
pub mod param_files;
pub(crate) mod podman;
pub mod queued;
pub mod record;
pub mod refusal;
pub mod report;
pub mod rerun;
pub mod resume;
pub mod route;
pub mod run;
pub mod runner;
pub mod session_events;
pub mod setup;
pub mod starlark;
pub mod stop;
pub mod task_runner;
pub mod term_img;
pub mod workflow;
pub mod workspace_runner;
pub mod workspace_state;
pub mod worktree;

/// The exit code of a run that finished with an invalid verdict, or ended at setup. It is not a
/// crash: the session log already holds the outcome, so a pod wrapper does not restart the run on it.
pub const INVALID_VERDICT_EXIT: u8 = 3;

/// The environment variable naming the task a turn runs, set by both the command runner and the
/// agent harness. Engine-provisioned, so [`crate::exposure`] carries it as standing disclosed
/// reach.
pub const TASK_NAME_ENV: &str = "CRUCIBLE_TASK";

/// Where a consumer finds what its ancestors declared. Under the workspace so a task reaches it
/// with a relative path, and named so it is obviously not the task's own work.
pub const STAGED_INPUTS: &str = "inputs";

/// Upstream results as JSON, set only while they fit [`INPUTS_ENV_MAX`].
pub const INPUTS_ENV: &str = "CRUCIBLE_INPUTS";
/// Path to a file holding the same JSON, always set.
pub const INPUTS_FILE_ENV: &str = "CRUCIBLE_INPUTS_FILE";
/// Linux refuses any one environment string over 128 KiB, and the whole environment shares
/// `ARG_MAX` with argv.
pub(crate) const INPUTS_ENV_MAX: usize = 64 * 1024;
