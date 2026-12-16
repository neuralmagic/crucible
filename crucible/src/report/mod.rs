//! The boundary between the orchestration loop and how it talks to a human.
//!
//! The loop (`crate::run_loop`) is written once and calls a [`reporter::Reporter`]; the
//! implementations are [`crate::report::console::ConsoleReporter`] (headless: plain lines,
//! for CI / in-cluster pods / pipes) and [`crate::report::stream::SessionReporter`] (NDJSON session
//! events). All drive the identical keep/discard logic, so headless is a first-class
//! mode, not a degraded fallback.

pub(crate) use crucible::evidence as evidence_client;
pub(crate) mod flow_dd;
pub(crate) mod sandbox_bind;
pub(crate) mod session;
