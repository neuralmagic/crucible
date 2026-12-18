use std::path::PathBuf;

/// Manifest-level rejections that belong to no single sub-table.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("inject destination {} is a directory", .path.display())]
    InjectDestIsDir { path: PathBuf },
    #[error("[[workspace.inject]] sources not found under {}:\n{}", .manifest_dir.display(), .missing.join("\n"))]
    InjectSrcMissing {
        manifest_dir: PathBuf,
        missing: Vec<String>,
    },
    #[error(
        "[workspace].inject entry {src:?} must stay under the manifest dir; inject from outside it with a table naming src and dst"
    )]
    InjectShorthandEscapes { src: String },
    #[error("[workspace].inject entry {pattern:?} matches no file under {}", .manifest_dir.display())]
    InjectPatternMatchesNothing {
        pattern: String,
        manifest_dir: PathBuf,
    },
    #[error("[workspace].inject entry {pattern:?} is not a valid glob: {reason}")]
    InjectPatternInvalid { pattern: String, reason: String },
    #[error("[repo] takes exactly one of url or path, not both")]
    RepoNeedsOneSource,
    #[error("[repo] needs url or path; only a playbook may omit it")]
    RepoRequired,
    #[error("[repo.overrides] needs a [repo] url or path to clone")]
    RepoOverridesWithoutSource,
    #[error("[repo.overrides] does nothing beside [workspace].setup_cmd, which replaces the clone")]
    RepoOverridesWithSetup,
    #[error(
        "repo.ref cannot be launched while the manifest lives inside [workspace].dir {workspace:?}: \
         the checked-out ref would supply its own manifest"
    )]
    RefWithManifestInWorkspace { workspace: String },
    #[error("[agent.sandbox] name {name:?} must be 1..=64 characters of [a-z0-9_-]")]
    SandboxName { name: String },
    #[error("[agent.sandbox.{name}] needs a non-empty image")]
    SandboxImage { name: String },
    #[error("[agent.sandbox.{name}] needs a non-empty actor_template for backend substrate")]
    SandboxActorTemplate { name: String },
    #[error(
        "[agent.sandbox.{name}] backend {backend} is not a sandboxed backend; use `openshell` or \
         `substrate`"
    )]
    SandboxBackend {
        name: String,
        backend: crate::manifest::backend::AgentBackend,
    },
    #[error(
        "[agent.sandbox.{name}]: sandbox backend substrate cannot enforce {missing}; remove those \
         declarations or select backend openshell"
    )]
    SandboxCapability { name: String, missing: String },
    #[error(
        "[agent.sandbox.{name}] cannot project secret {secret:?} into a substrate actor; \
         Agent Substrate enforces zero credentials inside the sandbox — inject credentials at \
         atenet-egress or external brokers instead"
    )]
    SandboxSubstrateSecret { name: String, secret: String },
    #[error(
        "[agent.sandbox.{name}] names secret {secret:?}, which no [[secret]] declares with an env \
         projection; a file secret reaches a sandbox only through a relay listed in `relays`"
    )]
    SandboxSecret { name: String, secret: String },
    #[error("[agent.sandbox.{name}] names relay {dest:?}, which no [[agent.relay]] declares")]
    SandboxRelay { name: String, dest: String },
    #[error(
        "[[secret]] {secret:?} projects to {env}, which the engine sets itself for the model; a \
         pack with named sandboxes cannot withhold it, so use another name"
    )]
    SandboxReservedEnv { secret: String, env: String },
    #[error("task {task:?} runs in sandbox {name:?}, which no [agent.sandbox.{name}] declares")]
    UnknownSandbox { task: String, name: String },
    #[error(
        "[workflow].env needs `edition = 2` at the top of the manifest; an edition-1 pack's host \
         commands inherit the engine's whole environment"
    )]
    EnvNeedsEdition,
    #[error(
        "a choices refresh takes no parameters, but {} supplied",
        names.join(", ")
    )]
    RefreshWithParams { names: Vec<String> },
    #[error("a choices refresh needs a compiled workflow source, and this manifest has none")]
    RefreshWithoutSource,
    #[error(
        "[workspace].carry_forward entry `{entry}` must be a non-empty workspace-relative path with no `.` or `..` component"
    )]
    BadCarryForward { entry: String },
    #[error("[workspace].carry_forward is not supported in a composite manifest")]
    CompositeCarryForward,
    #[error(
        "[agent.overrides] is not supported in a composite manifest: a composite takes no launch values"
    )]
    CompositeOverrides,
    #[error(
        "[agent.codex].api_key `{name}` must be uppercase letters, digits, and underscore: it names one of the deployment's OpenAI keys, not an arbitrary host credential"
    )]
    BadCodexApiKey { name: String },
    #[error(
        "[[workspace.artifact]] embed/upload `{embed}` must be a bare file name (no path separators)"
    )]
    BadArtifactEmbed { embed: String },
    #[error("[[workspace.artifact]] is not supported in a composite manifest")]
    CompositeArtifact,
    #[error(
        "nothing can consume the supplied parameter(s) {}: this manifest carries its tasks \
         inline or declares no [workflow], so there is no source to bind them against",
        .names.join(", ")
    )]
    UnconsumableParams { names: Vec<String> },
}
