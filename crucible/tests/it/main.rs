//! Integration tests, one module per area, linked into one test binary.

mod authoring_e2e;
mod blocks_e2e;
mod budget_e2e;
mod call_e2e;
mod checkpoint_e2e;
mod compile_anchors;
mod compile_warnings;
mod contract_version;
mod deps_e2e;
mod early_completion_e2e;
#[cfg(feature = "publish")]
mod edition_migration;
mod example_plans;
mod history_e2e;
mod optimize_loop_example;
mod optimize_loop_verifier;
mod plan_params;
mod podman_execution;
mod render_parity;
mod rerun_e2e;
mod resume_e2e;
mod route_e2e;
mod stop_e2e;
mod task_sdk_contract;
mod task_timing_e2e;
mod transcript_e2e;
mod vllm_agent_build_example;
mod vllm_build_bench_example;
mod vllm_hill_climb_example;
mod workflow_json;
