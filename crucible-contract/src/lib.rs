//! The turn-result wire contract.
//!
//! One crate that `crucible`, `crucible-controller`, and `crucible-broker` all depend on, so the
//! termination-message envelope, the ingest bodies, and the session-log types are serde
//! round-trips of the *same* types on both sides, which makes schema drift a compile error.
//! The crate depends on serde only, with no async runtime and no kube client.

pub mod admission;
pub mod agent_servers;
pub mod artifact;
pub mod ask;
pub mod buildit;
pub mod calls;
pub mod cluster_link;
pub mod command;
pub mod console;
pub mod decision;
pub mod decision_request;
pub mod distress;
pub mod driver_env;
pub mod emits;
pub mod envelope;
pub mod event;
pub mod execution;
pub mod frames;
pub mod git;
pub mod history;
pub mod identity;
pub mod inference;
pub mod json;
pub mod link;
pub mod markers;
pub mod mcp;
pub mod mcp_message;
pub mod oauth;
pub mod outputs;
pub mod pack_tree;
pub mod path;
pub mod queue;
pub mod refine;
pub mod report;
pub mod sandbox;
pub mod scope;
pub mod session;
pub mod task_servers;
pub mod tier;
pub mod verdict;

/// The controller/engine contract version, as semver. Bump it on any change to a typed document
/// that crosses the controller/engine boundary: the termination envelope, the ingest bodies, the
/// admission and session wire types, the identity digests. The engine prints it via
/// `crucible --contract-version` and the runtime image carries it as the
/// `io.crucible.contract-version` OCI label, so a deployed image can be matched against the
/// controller it talks to without a probe.
pub const CONTRACT_VERSION: &str = "1.27.0";

pub use admission::{
    ADMISSION_WIRE_VERSION, AdmissionEvent, AdmissionKey, AdmissionOutcome, AdmittedInput,
    SteerSource,
};
pub use artifact::{ArtifactKind, ArtifactRef, EvidenceRefused, EvidenceStored, content_digest};
pub use ask::{Ask, AskKey, AskKeyError};
pub use envelope::{Envelope, EnvelopeKind, SCHEMA_VERSION, TERMINATION_MESSAGE_CAP, Usage};
pub use event::{AgentEvent, ModelUsage, RawStream, Tokens};
pub use identity::{
    ComponentIdentity, FORMAT_VERSION as IDENTITY_FORMAT_VERSION, RigIdentity, RunIdentity,
};
pub use link::{
    ExternalLink, ExternalUrl, LinkError, LinkKind, LinkProvider, MAX_URL_LEN, decode_links,
};
pub use markers::{
    ENV_CONTROLLER_URL, ENV_POD_NAME, ENV_POD_TOKEN, ENV_RUN_DISPLAY_NAME, ENV_RUN_NAME,
    ENV_UI_BASE_URL, MANAGED_BY_KEY, MANAGED_BY_SELECTOR, MANAGED_BY_VALUE, RANK_ACTIVITY_MARKER,
    RUN_SESSION_DELIMITER, RUN_SESSION_ECHO_MARKER, RUN_SESSION_ECHO_MAX, RUN_SESSION_UNDELIVERED,
    SCOPE_ACTIVITY_MARKER, SCOPE_PACK_MARKER, SCOPE_PROGRESS_MARKER, SCOPE_REPORT_MARKER,
    SCOPE_TRANSCRIPT_MARKER, VERDICT_MARKER, parse_session_echo,
};
pub use outputs::{
    BoundSource, BoundViolation, ENV_OUTPUT_PARAMS, ENV_OUTPUTS, ENV_SESSION_LOG,
    OUTPUTS_WIRE_VERSION, OpenScope, OutputKind, ResolvedOutput, ResolvedOutputs, ResolvedTarget,
};
pub use refine::{
    Attack, AttackKind, ControlEvidence, FailureEvidence, ReadingEvidence, RoundKind, RoundOutcome,
    RoundRecord, SelftestEvidence, parse_rounds, render_rounds_json,
};
pub use report::{REPORT_FILE, ReportResult, RunReport, RunVerdict, TaskReport};
pub use scope::{ScopeReport, StageName, StageResult};
pub use session::{
    BlockedReasonKind, LoopPhase, PrLinkWire, RowWire, SessionEvent, TaskBlocked, TransportCause,
    WIRE_VERSION, decode, encode,
};
pub use tier::{Disposition, Tier, TierParseError};
pub use verdict::{GroundedErrorKind, GroundedVerdict};
