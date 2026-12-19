# Agent Substrate backend (experimental)

> **Status: Experimental.** Available on `main` behind explicit opt-in (`--agent-backend substrate`, `[agent.sandbox.<name>].backend = "substrate"`, and `CONTROLLER_PLAYBOOK_EXECUTOR=substrate`). OpenShell remains the default sandbox backend.

Crucible supports [Agent Substrate](https://github.com/agent-substrate/substrate) (`v1.1.0`, `substrate.ateapi.v1.Control`) at two boundaries:

- **Level A (`SandboxBackend`)**: Per-turn agent isolation (`crucible/src/substrate/mod.rs`), driving `substrate.ateapi.v1.Control` gRPC (`CreateAtespace`, `CreateActor`, `GetActor`, `CreateActorEgressPolicy`, `GetActorEgressPolicy`, `UpdateActorEgressPolicy`, `MintActorJwt`, `MintActorCertificate`, `SuspendActor`, `ResumeActor`, `RevertActor`, `DeleteActor`) over system OpenSSL TLS (`crucible-crypto`) and streaming `AgentEvent` NDJSON from `atenet-router` (`POST /turn` with `ate-target-actor: <atespace>/<actor>`). Successful hibernating turns suspend with `DURABILITY_MODE_SYNCHRONOUS` so the snapshot is committed to durable object storage before returning; failed or timed-out turns under `Disposition::Hibernate` call `RevertActor` to roll back strictly to that durable `SUSPENDED` snapshot instead of checkpointing dirty state or pruning prior turns' node-local checkpoints.
- **Level 2 (`WorkRuntime`)**: Controller-managed playbook run lifecycle (`crucible-controller/src/runs/runtime.rs`), checkpointing an actor's RAM and filesystem (`SNAPSHOT_FIDELITY_MEMORY`) to object storage when waiting on human review (`route.Human()`) or CI checks and resuming onto a warm `WorkerPool` when the blocking event settles.

## OpenShell vs. Agent Substrate

| Dimension | Agent Substrate (`v1.1.0`) | OpenShell |
| --- | --- | --- |
| **Best fit** | Thin/medium agents (triage, review, planning, MCP/API tool-calling) and multi-hour runs that pause for human review or CI | Local/Podman setups and thick codegen agents needing in-guest per-binary egress or Landlock `read_only_paths` |
| **Isolation** | Dedicated **gVisor (`runsc`)** or **Cloud Hypervisor microVM** (`sandboxClasses: [{ name: gvisor \| microvm }]`) per actor; plain Linux containers are not supported | Native Linux container (Podman or Kubernetes sibling pod) |
| **State & lifecycle** | Full RAM + FS snapshots (`Disposition::Hibernate` / warm `Resume`), zero idle compute between turns | Ephemeral per-turn sandbox with worktree sync |
| **Egress & FS policy** | Default-deny private network stack, DNS relay gated by egress policy, mTLS ingress via `atenet-router`, live per-actor `EgressPolicy` pushed to `atenet-egress` before every `ResumeActor` | Adds in-guest `per_binary_egress` (`binaries`/`deny_binaries`), Landlock `fs_confinement` (`read_only_paths`), and `denial_telemetry` |
| **Identity & secrets** | **Zero credentials in sandbox**: per-actor SPIFFE X.509 (`MintActorCertificate`) + on-demand OIDC JWTs (`MintActorJwt`) and RFC 8693 token exchange / `ate-secret://` header replacement injected by `atenet-egress` via `HttpRuleEffects`; `credential_relay` and `secrets` projection are refused fail-closed | SPIFFE SVID + optional ephemeral `credential_relay` files and declared env secrets |

## Mixing OpenShell and Substrate in one workflow

Named sandboxes (`[agent.sandbox.<name>]`) accept `backend`, `actor_template`, `worker_pool`, `binaries`, and `read_only_paths`. Tasks select a profile with `agent(sandbox = "...")` with no Starlark DSL changes:

```toml
[agent]
backend = "openshell"

[[agent.relay]]
dest = ".kube/config"
from_file = "/run/secrets/kubeconfig"

[agent.sandbox.triage]
backend = "substrate"
actor_template = "crucible-actor"
worker_pool = "thin-gvisor"
mcp = ["jira", "github"]
endpoints = ["api.anthropic.com:443:read-write"]

[agent.sandbox.codegen]
backend = "openshell"
image = "ghcr.io/org/rust-toolchain@sha256:..."
relays = [".kube/config"]
binaries = ["/usr/local/bin/claude"]
read_only_paths = ["/opt/tools"]
endpoints = ["crates.io:443:read-only"]
```

Fail-closed validation runs at both `crucible check` time and turn dispatch (`admit_policy()`):

- Declaring `secrets`, `relays`, `binaries`, or `read_only_paths` on a `substrate` profile is rejected.
- `tls_skip_endpoints` is rejected by `SubstrateEgressPolicy::compile()` (`crucible/src/substrate/egress.rs`).
- Before every `ResumeActor`, Crucible pushes the compiled default-deny rules through `CreateActorEgressPolicy` (falling back on `AlreadyExists` to `GetActorEgressPolicy` + `UpdateActorEgressPolicy` with `uid`/`version` preconditions).
- At turn time, `filtered_turn_env()` strips declared `[[secret]]` env vars, standard model/cloud credential keys, and any value matched by `Redactor` before sending `POST /turn`.

## Actor identity and `MintActorJwt` / `MintActorCertificate`

In Substrate `v1.1.0`, actors never hold their own identity tokens or API keys:

- **Automatic outbound injection**: `atenet-egress` invokes `MintActorJwt` (and `MintActorCertificate` when the `EgressClientCertificates` preview gate is enabled) on the outbound path whenever an `EgressPolicy` rule declares `HttpRuleEffects.replace_headers` with `actor_jwt`, `token_exchange` (RFC 8693), or `credential_uri` (`ate-secret://...`).
- **Control-plane client support**: `AteApiClient` (`crucible/src/ateapi.rs`) also exposes `mint_actor_jwt()` (returning a `MintedActorJwt` whose `Debug` impl redacts the token) and `mint_actor_certificate()`, plus the full `HttpRuleEffects` / `CredentialHeader` / `ActorJwtSource` / `TokenExchangeSource` wire types.
- **TLS passthrough vs. MITM interception**: Rules without header-replacement effects compile to `TlsPassthroughRule` (strict SNI + port allowlisting without requiring the actor image to trust the egress MITM CA). Rules that inject headers via `HttpsRule.effects` require the actor template to mount Substrate's `egress-mitm.ate.dev` + `system-roots.ate.dev` trust bundle.

## MCP authentication (RFC 8693 token exchange)

When a controller-launched run grants MCP servers (`CRUCIBLE_AGENT_SERVERS`, `CRUCIBLE_AGENT_TOKEN_ENDPOINT`, `CRUCIBLE_AGENT_SVID_AUDIENCE`), `SubstrateSandboxBackend` bridges Substrate's zero-credential identity model with Crucible's OAuth authorization server (`/oauth/token`):

1. **Actor binding**: Before `ResumeActor`, the engine registers the actor via `POST /api/sandbox-bindings/runs/{run_id}` with `sandbox_id = "<atespace>.<actor>"` and `substrate_atespace = "<atespace>"`. The controller verifies the actor exists in `ate-api-server` (`GetActor`) before recording the binding in `run_sandboxes`.
2. **Egress token-exchange rule**: `SubstrateEgressPolicy::to_proto_rules_with_mcp()` compiles each granted MCP server into an `HttpsRule` (or `HttpRule`) carrying `HttpRuleEffects.replace_headers` for `Authorization: Bearer ` backed by a `TokenExchangeSource` pointing at the controller's `https://` `/oauth/token` endpoint.
3. **Actor runner `.mcp.json`**: `POST /turn` passes `mcp_servers` with a placeholder `Authorization: Bearer substrate-egress-injected` header; `docker/substrate-actor-runner.mjs` writes `.mcp.json` in the turn workspace so `atenet-egress` replaces the placeholder on every outbound MCP request.
4. **Controller verification**: Configure `CONTROLLER_AGENT_SUBSTRATE_ISSUER=<cluster>=<ate_idp_issuer>[|<jwks_uri>]` on `crucible-controller`. When `atenet-egress` posts RFC 8693 `grant_type=urn:ietf:params:oauth:grant-type:token-exchange` with `subject_token_type=urn:ietf:params:oauth:token-type:jwt`, the controller verifies the `ate-idp-server` JWT, checks `sub = actor/<atespace>/<name>` against `run_sandboxes`, and mints a short-lived ES256 MCP access token (`sub = launcher`, `act.sub = actor/<atespace>/<name>`).

> **Note**: `atenet-egress` requires `token_url` to use `https://`, and for `https://` MCP servers the `ActorTemplate` must mount Substrate's `egress-mitm.ate.dev` + `system-roots.ate.dev` trust bundle (`SSL_CERT_FILE` / `NODE_EXTRA_CA_CERTS`).

## Environment variables

| Variable | Required | Default | Purpose |
| --- | --- | --- | --- |
| `CRUCIBLE_SUBSTRATE_ENDPOINT` | Yes | — | `substrate.ateapi.v1.Control` gRPC URI (e.g. `https://api.ate-system.svc:443`) |
| `CRUCIBLE_SUBSTRATE_ACTOR_TEMPLATE` | Yes (unless set on profile) | — | `ActorTemplate` name in `CRUCIBLE_SUBSTRATE_ATESPACE` |
| `CRUCIBLE_SUBSTRATE_ATESPACE` | No | `crucible-spike` | Substrate atespace |
| `CRUCIBLE_SUBSTRATE_WORKER_POOL` | No | — | Optional `WorkerPool` label selector (`ate.dev/worker-pool`); overridden by profile `worker_pool` |
| `CRUCIBLE_SUBSTRATE_ROUTER_URL` | No | — | `atenet-router` HTTPS/HTTP base URL for `POST /turn` (or `POST /run` in controller) |
| `CRUCIBLE_SUBSTRATE_ACTOR_PORT` | No | `80` | Actor runner HTTP port encoded in `Host` (port `80` omits `:80`; matches `atenet-router` v1.1.0 default) |
| `CRUCIBLE_SUBSTRATE_CA_FILE` | No | System roots | PEM CA bundle (`servicedns.podcert.ate.dev` trust bundle) |
| `CRUCIBLE_SUBSTRATE_CLIENT_CERT_FILE` | No | — | PEM client certificate (or combined `podCertificate` `credential-bundle.pem`) for `atenet-router` mTLS |
| `CRUCIBLE_SUBSTRATE_CLIENT_KEY_FILE` | No | — | Separate PEM private key when `CRUCIBLE_SUBSTRATE_CLIENT_CERT_FILE` holds only the certificate chain |
| `CRUCIBLE_SUBSTRATE_TLS_DOMAIN` | No | URI host | TLS SNI server name override (e.g. `api.ate-system.svc` over port-forward) |
| `CRUCIBLE_SUBSTRATE_TOKEN` | No | — | ServiceAccount JWT with audience `api.ate-system.svc` |
| `CRUCIBLE_SUBSTRATE_TOKEN_FILE` | No | `/var/run/secrets/kubernetes.io/serviceaccount/token` | File holding the bearer JWT when `CRUCIBLE_SUBSTRATE_TOKEN` is unset |

Controller Level 2 execution is enabled with `CONTROLLER_PLAYBOOK_EXECUTOR=substrate`.

## Cluster setup (`agent-substrate/substrate` `v1.1.0`)

### Kubernetes prerequisites

Agent Substrate `v1.1.0` uses `podcertificate-controller` and Kubernetes `PodCertificate` / `ClusterTrustBundle` projected volumes. The target cluster's kube-apiserver and kubelets must enable:

- Feature gates: `ClusterTrustBundle=true`, `ClusterTrustBundleProjection=true`, `PodCertificateRequest=true`
- API runtime config: `certificates.k8s.io/v1beta1=true`

Clusters without those beta APIs (for example standard OpenShift `Default` feature-gate profiles) cannot run `v1.1.0`'s `podcertificate-controller` until those Kubernetes APIs are enabled.

### Local `kind` cluster

Run the reproducible smoke harness (provisions a `kind` cluster with the required feature gates, installs `ghcr.io/agent-substrate/substrate:*:v1.1.0` via `cmd/ate-setup`, creates a `WorkerPool` and `ActorTemplate`, and runs the live `ateapi` round-trip including `CreateActorEgressPolicy`, `UpdateActorEgressPolicy`, and `MintActorJwt`):

```sh
scripts/substrate-kind-e2e.sh          # kind + Substrate v1.1.0 + live ateapi round-trip
scripts/substrate-kind-e2e.sh --serve  # also boot standalone controller on 127.0.0.1:8879
scripts/substrate-kind-e2e.sh --teardown
```

### Multi-node / bare-metal cluster

1. **Install `v1.1.0` pre-built images with `cmd/ate-setup`** from a `v1.1.0` checkout of `https://github.com/agent-substrate/substrate`:

   ```sh
   go run ./cmd/ate-setup deploy ate-system \
     --image-repo ghcr.io/agent-substrate/substrate \
     --image-tag v1.1.0 \
     --sandbox-classes=gvisor \
     --storage-bucket-name="$BUCKET" \
     --snapshot-location="$SNAPSHOT_LOCATION" \
     --credential-provider='{"name":"k8s.io"}' \
     --ingress-allowed-spiffe-ids="spiffe://cluster.local/ns/ate-system/sa/atenet-client"
   ```

2. **Pin homogeneous CPU nodes per `WorkerPool` for gVisor restore**: `runsc restore` enforces exact x86 CPU `FeatureSet` parity between the node that captured a snapshot and the node restoring it. On heterogeneous clusters, pin each `WorkerPool` with `spec.template.nodeAffinity` (for example on `feature.node.kubernetes.io/cpu-model.id`) and label it with `ate.dev/worker-pool` for profile-level routing:

   ```yaml
   apiVersion: ate.dev/v1
   kind: WorkerPool
   metadata:
     name: crucible-workers
     namespace: crucible-spike
     labels:
       ate.dev/worker-pool: crucible-workers
   spec:
     workerImage: ghcr.io/agent-substrate/substrate/ateworker-gvisor:v1.1.0
     replicas: 2
     sandboxClasses:
       - name: gvisor
     template:
       nodeAffinity:
         requiredDuringSchedulingIgnoredDuringExecution:
           nodeSelectorTerms:
             - matchExpressions:
                 - key: feature.node.kubernetes.io/cpu-model.id
                   operator: In
                   values: ["85"]
   ```

3. **Create the `ActorTemplate` through `kubectl ate`** (`ActorTemplate` is a Substrate API resource in `v1.1.0`, not a Kubernetes CRD):

   ```sh
   kubectl ate create atespace crucible-spike
   kubectl ate create actor-template -f actor-template.yaml
   ```

4. **Run the live smoke tests** (with `svc/api` port-forwarded to `127.0.0.1:48443`, the `servicedns` `ClusterTrustBundle` PEM extracted, and an `ate-client` token minted for audience `api.ate-system.svc`):

   ```sh
   CRUCIBLE_SUBSTRATE_ENDPOINT=https://127.0.0.1:48443 \
   CRUCIBLE_SUBSTRATE_CA_FILE=/tmp/ateapi-ca.crt \
   CRUCIBLE_SUBSTRATE_TLS_DOMAIN=api.ate-system.svc \
   CRUCIBLE_SUBSTRATE_TOKEN_FILE=/tmp/ateapi-token \
   CRUCIBLE_SUBSTRATE_ATESPACE=crucible-spike \
   CRUCIBLE_SUBSTRATE_ACTOR_TEMPLATE=crucible-smoke \
     cargo test -p crucible --bin crucible \
       substrate::tests::live_substrate_backend_hibernate_resume_destroy_round_trip \
       -- --ignored --nocapture
   ```

## Tracing

Every Substrate operation emits structured `tracing` spans (`ateapi.*`, `substrate_turn`, `substrate.*`, `substrate_runtime.*`) and injects W3C `traceparent` / `tracestate` into `AteApiClient` gRPC metadata, `atenet-router` `POST /turn` HTTP headers, and the actor's `TRACEPARENT` / `TRACESTATE` environment variables so spans correlate across `ate-api-server`, `atelet`, and `atenet-router`.

## Current limitations

- **Workspace diff sync**: Level A `POST /turn` persists a per-session Git workspace inside the actor across hibernate/resume and syncs `PLAN_TASK_RESULT.json` back to the host workspace for playbook grading via the `substrate_task_result` stream frame, but does not yet upload host worktree diffs in or pull commits back automatically; use Substrate profiles for read-only/MCP tasks or pair with an OpenShell profile for host-worktree codegen until full diff sync lands.
- **OpenShift DNS NetworkPolicy**: `ate-controller` generates a `WorkerPool` egress `NetworkPolicy` permitting UDP/TCP port `53`; on OpenShift clusters whose `openshift-dns` pods listen on target port `5353`, add an additive egress `NetworkPolicy` permitting `WorkerPool` pods to reach `openshift-dns` on UDP/TCP `5353`.
- **Custom manifest `replace_headers`**: Controller-granted MCP servers automatically emit `TokenExchangeSource` rules; exposing custom per-endpoint `ate-secret://` `credential_uri` rules in `crucible.toml` is a planned follow-up.
- **MicroVM `SandboxConfig`**: `WorkerPool` routing supports `microvm` (Cloud Hypervisor) pools, but the cluster operator must install a `SandboxConfig` with `sandboxClass: microvm` assets (`cloud-hypervisor`, kernel, rootfs).
