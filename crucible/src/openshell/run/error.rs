/// Failures of the `openshell` CLI shell-outs and the private-transcript path checks. The
/// surrounding turn plumbing stays `anyhow`; these are the checks this module owns.
#[derive(Debug, thiserror::Error)]
pub enum OpenshellCliError {
    #[error("openshell {label} cancelled (interrupt)")]
    Cancelled { label: String },
    #[error("openshell {label} failed: {stderr}")]
    Failed { label: String, stderr: String },
    #[error(
        "the agent exited {code} without producing a verdict; its stderr is replayed above (the \
         sandbox wrapper cds, sources the env script, then redirects the prompt, so a non-zero \
         exit can mean any of those failed before the agent ran)"
    )]
    AgentExit { code: i32 },
    #[error(
        "the sandbox exec stream broke before the agent reported an exit ({code:?}: {message}); \
         whatever the turn had already done is neither complete nor reportable"
    )]
    ExecStreamBroke { code: tonic::Code, message: String },
    #[error(
        "private session locator {locator:?} is not a {harness} transcript of session {session}"
    )]
    LocatorOutsideConfigDir {
        harness: &'static str,
        locator: String,
        session: String,
    },
    #[error(
        "{harness} transcript {transcript:?} does not belong to the admitted session {session}"
    )]
    TranscriptSessionMismatch {
        harness: &'static str,
        transcript: String,
        session: String,
    },
    #[error(
        "workspace retrieval failed after bounded retry; sandbox '{sandbox}' was preserved for operator recovery: {detail}"
    )]
    WorkspaceRecovery { sandbox: String, detail: String },
    #[error(
        "the {harness} harness authenticates with a direct API key, and neither OPENAI_API_KEY \
         nor ANTHROPIC_API_KEY is set"
    )]
    NoApiKey { harness: &'static str },
}

/// Why a turn's model API key cannot be bound to its endpoint. The egress proxy injects the key,
/// so the endpoint has to be an allowlisted rule whose TLS the proxy terminates.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum InferenceKeyError {
    #[error(
        "the inference endpoint {endpoint} is not in the sandbox egress allowlist; its API key is \
         injected only on an allowlisted endpoint (add {endpoint} to [agent.openshell].endpoints)"
    )]
    NotAllowlisted { endpoint: String },
    #[error(
        "the inference endpoint {endpoint} is in [agent.openshell].tls_skip_endpoints; the egress \
         proxy injects its API key, which needs the TLS it skips (remove {endpoint} from the list)"
    )]
    TlsSkipped { endpoint: String },
}
