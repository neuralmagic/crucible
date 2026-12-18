# Agent Substrate backend (experimental)

> **Status: Experimental.** Available on `main` behind explicit opt-in (`--agent-backend substrate`, `[agent.sandbox.<name>].backend = "substrate"`, and `CONTROLLER_PLAYBOOK_EXECUTOR=substrate`). OpenShell remains the default sandbox backend.

Crucible supports [Agent Substrate](https://github.com/kagent-dev/substrate) (`v0.0.9`) at two boundaries:

- **Level A (`SandboxBackend`)**: Per-turn agent isolation (`crucible/src/substrate/mod.rs`), driving `ateapi.Control` gRPC (`EnsureAtespace`, `CreateActor`, `GetActor`, `SuspendActor`, `ResumeActor`, `DeleteActor`) over system OpenSSL TLS and streaming `AgentEvent` NDJSON from `atenet-router` (`POST /turn`).
- **Level 2 (`WorkRuntime`)**: Controller-managed playbook run lifecycle (`crucible-controller/src/runs/runtime.rs`), checkpointing an actor's RAM and filesystem to Zstd snapshots in S3 when waiting on human review (`route.Human()`) or CI checks and resuming onto a warm `WorkerPool` when the blocking event settles.

## OpenShell vs. Agent Substrate

| Dimension | Agent Substrate | OpenShell |
| --- | --- | --- |
| **Best fit** | Thin/medium agents (triage, review, planning, MCP/API tool-calling) and multi-hour runs that pause for human review or CI | Local/Podman setups and thick codegen agents needing in-guest per-binary egress or Landlock `read_only_paths` |
| **Isolation** | Dedicated **gVisor (`runsc`)** or **Cloud Hypervisor microVM** (`sandboxClass: gvisor \| microvm`) per actor; plain Linux containers are not supported | Native Linux container (Podman or Kubernetes sibling pod) |
| **State & lifecycle** | Full RAM + FS Zstd snapshots to S3 (`Disposition::Hibernate` / warm `Resume`), zero idle compute between turns | Ephemeral per-turn sandbox with worktree sync |
| **Egress & FS policy** | Default-deny private network stack, inbound only via `atenet-router`, replaceable `atenet-egress` PEP | Adds in-guest `per_binary_egress` (`binaries`/`deny_binaries`), Landlock `fs_confinement` (`read_only_paths`), and `denial_telemetry` |
| **Identity & secrets** | **Zero credentials in sandbox**: short-lived per-actor SPIFFE X.509 + on-demand JWTs injected at `atenet-egress`; `credential_relay` and `secrets` projection are refused fail-closed | SPIFFE SVID + optional ephemeral `credential_relay` files and declared env secrets |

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
- At turn time, `filtered_turn_env()` strips declared `[[secret]]` env vars, standard model/cloud credential keys, and any value matched by `Redactor` before sending `POST /turn`.

## Environment variables

| Variable | Required | Default | Purpose |
| --- | --- | --- | --- |
| `CRUCIBLE_SUBSTRATE_ENDPOINT` | Yes | — | `ateapi.Control` gRPC URI (e.g. `https://api.ate-system.svc:443`) |
| `CRUCIBLE_SUBSTRATE_ACTOR_TEMPLATE` | Yes (unless set on profile) | — | `ActorTemplate` name in `CRUCIBLE_SUBSTRATE_ATESPACE` |
| `CRUCIBLE_SUBSTRATE_ATESPACE` | No | `crucible-spike` | Substrate atespace (Kubernetes namespace) |
| `CRUCIBLE_SUBSTRATE_WORKER_POOL` | No | — | Optional `WorkerPool` name (`gvisor` or `microvm` pool); overridden by profile `worker_pool` |
| `CRUCIBLE_SUBSTRATE_ROUTER_URL` | No | — | `atenet-router` HTTP base URL for `POST /turn` (or `POST /run` in controller) |
| `CRUCIBLE_SUBSTRATE_ACTOR_PORT` | No | `8080` | Actor runner HTTP port encoded in `Host` (port `80` omits `:80`) |
| `CRUCIBLE_SUBSTRATE_CA_FILE` | No | System roots | PEM CA bundle from `configmap/ateapi-ca` in `ate-system` |
| `CRUCIBLE_SUBSTRATE_TLS_DOMAIN` | No | URI host | TLS SNI server name override (e.g. `api.ate-system.svc` over port-forward) |
| `CRUCIBLE_SUBSTRATE_TOKEN` | No | — | ServiceAccount JWT with audience `api.ate-system.svc` |
| `CRUCIBLE_SUBSTRATE_TOKEN_FILE` | No | `/var/run/secrets/kubernetes.io/serviceaccount/token` | File holding the bearer JWT when `CRUCIBLE_SUBSTRATE_TOKEN` is unset |

Controller Level 2 execution is enabled with `CONTROLLER_PLAYBOOK_EXECUTOR=substrate`.

## Cluster setup

### Local `kind` cluster

Run the reproducible smoke harness:

```sh
scripts/substrate-kind-e2e.sh          # install Substrate v0.0.9 + live ateapi round-trip
scripts/substrate-kind-e2e.sh --serve  # also boot standalone controller on 127.0.0.1:8879
scripts/substrate-kind-e2e.sh --teardown
```

### OpenShift / bare-metal cluster

1. **Match the cluster OIDC issuer**: Read the cluster's ServiceAccount issuer before installing the Helm chart (OpenShift typically uses `https://kubernetes.default.svc` rather than `https://kubernetes.default.svc.cluster.local`):

   ```sh
   ISSUER=$(kubectl get --raw /.well-known/openid-configuration | jq -r .issuer)
   ```

2. **Create namespaces and grant SCCs**:

   ```sh
   kubectl create namespace ate-system
   kubectl create namespace crucible-spike
   kubectl label namespace ate-system crucible-spike \
     pod-security.kubernetes.io/enforce=privileged \
     pod-security.kubernetes.io/audit=privileged \
     pod-security.kubernetes.io/warn=privileged --overwrite
   oc adm policy add-scc-to-user privileged -z atelet -n ate-system
   oc adm policy add-scc-to-user anyuid -z default -z ate-api-server -z ate-controller -z atenet-router -z atenet-dns -n ate-system
   oc adm policy add-scc-to-user privileged -z default -n crucible-spike
   ```

3. **Install Agent Substrate v0.0.9**:

   ```sh
   helm upgrade --install substrate-crds oci://ghcr.io/kagent-dev/substrate/helm/substrate-crds \
     --version 0.0.9 --namespace ate-system --wait
   helm upgrade --install substrate oci://ghcr.io/kagent-dev/substrate/helm/substrate \
     --version 0.0.9 --namespace ate-system \
     --set auth.jwt.issuer="$ISSUER" --wait --timeout 5m
   ```

4. **Pin homogeneous CPU nodes per `WorkerPool` for gVisor restore**: `runsc restore` enforces exact x86 CPU `FeatureSet` parity between the node that captured a snapshot and the node restoring it. On heterogeneous bare-metal clusters, pin each `WorkerPool` with `spec.template.nodeAffinity` (for example on `feature.node.kubernetes.io/cpu-model.id`) so cross-node restores land on identical CPU models:

   ```yaml
   apiVersion: ate.dev/v1alpha1
   kind: WorkerPool
   metadata:
     name: crucible-workers
     namespace: crucible-spike
   spec:
     ateomImage: ghcr.io/kagent-dev/substrate/ateom-gvisor:v0.0.9
     replicas: 2
     sandboxClass: gvisor
     template:
       nodeAffinity:
         requiredDuringSchedulingIgnoredDuringExecution:
           nodeSelectorTerms:
             - matchExpressions:
                 - key: feature.node.kubernetes.io/cpu-model.id
                   operator: In
                   values: ["85"]
   ```

5. **Run the live smoke tests** (with `svc/api` port-forwarded to `127.0.0.1:48443`, `ateapi-ca` extracted, and an `ate-client` token minted for audience `api.ate-system.svc`):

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

- **Workspace diff sync**: Level A `POST /turn` persists a per-session Git workspace inside the actor across hibernate/resume, but does not yet upload host worktree diffs in or pull commits back automatically; use Substrate profiles for read-only/MCP tasks or pair with an OpenShell profile for host-worktree codegen until sync lands.
- **Live `atenet-egress` PEP push**: `SubstrateEgressPolicy::compile()` validates and compiles the turn's default-deny L7 policy and logs its digest, but does not yet push per-actor rules to an external `atenet-egress` PEP API.
- **MicroVM `SandboxConfig`**: `WorkerPool` routing supports `microvm` (Cloud Hypervisor) pools, but the cluster operator must install a `SandboxConfig` with `sandboxClass: microvm` assets (`cloud-hypervisor`, kernel, rootfs).
