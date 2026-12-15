# Disposable Kubernetes environments (`crucible-kueue`)

`crucible-kueue` can provision disposable, per-run Kubernetes control planes (vCluster
`LLMWorkloadEnvironment` resources) and expose each environment's guest Kubernetes API through an
authenticated HTTPS reverse proxy. Playbook tasks and sandboxed agents can install arbitrary CRDs,
operators, Kustomize overlays, and Helm charts inside their own virtual cluster while every
scheduled workload is still admitted and accounted for by the host cluster's Kueue `LocalQueue`.

## Architecture and trust boundaries

```text
  loop namespace (crucible-system)                sandbox namespace (crucible-sandboxes)
  ┌──────────────────────────────────────┐        ┌──────────────────────────────────────┐
  │ loop pod                             │        │ <run>-gw pod (crucible openshell-gw) │
  │  ├─ command task (crucible_kueue.py) │        │  mounts ConfigMap/crucible-kueue-ca  │
  │  │   kubectl / helm / kustomize      │        │  writes additional_ca_bundle         │
  │  └─ mounts Secret/crucible-kueue-ca  │        └──────────────────┬───────────────────┘
  │     (ca.crt only)                    │                           │ creates immutable CM
  └──────────────────┬───────────────────┘                           ▼
                     │                            ┌──────────────────────────────────────┐
                     │                            │ os-supervisor (--additional-ca-bundle)│
                     │                            │  └─ sandboxed agent (Claude / Codex) │
                     │                            └──────────────────┬───────────────────┘
                     │ HTTPS (Bearer JWT, verified by ca.crt)        │ HTTPS (MCP /mcp)
                     ▼                                               ▼
  ┌──────────────────────────────────────────────────────────────────────────────────────┐
  │ crucible-kueue (HTTPS :8850, OpenSSL 3 with mtime hot-reload of crucible-kueue-tls)  │
  │  ├─ /mcp                              MCP tools (environment_create/apply/delete/...)│
  │  └─ /environments/{name}/k8s/{*path}  Guest K8s API reverse proxy                    │
  └──────────────────┬───────────────────────────────────────────────┬───────────────────┘
                     │ admin kubeconfig (never leaves server)        │ host Kueue SAR +
                     ▼                                               │ LocalQueue/default
  ┌──────────────────────────────────────┐                           ▼
  │ Guest vCluster API server            │        ┌──────────────────────────────────────┐
  │  ├─ user CRDs / charts / namespaces  │───────▶│ Host Kueue + cluster scheduler       │
  │  └─ protected crucible-kueue-*       │ synced │  (enforces quotas, SCC, GPU limits)  │
  │     admission policies               │ pods   └──────────────────────────────────────┘
  └──────────────────────────────────────┘
```

Key properties:

- **The guest administrator kubeconfig never leaves `crucible-kueue`.** Callers authenticate with
  their normal `crucible-kueue` bearer token (a controller-minted per-run JWT or a person token).
- **The CA private key never leaves the `crucible-kueue` namespace.** Loop pods mount only the
  `ca.crt` key of `Secret/crucible-kueue-ca`; isolated gateway pods in `sandbox_namespace` mount a
  `ConfigMap/crucible-kueue-ca` containing only `ca.crt`.
- **Host admission stays intact.** Guest pods synced to the host cluster are admitted through the
  host namespace's Kueue `LocalQueue`, and `crucible-kueue` refuses any proxy write that attempts
  to modify its `crucible-kueue-*` admission policies.

## In-cluster cert-manager TLS

`k8s.io/client-go` (used by `kubectl` and `helm`) refuses to send `Authorization: Bearer` headers
over plain `http://`. Running `crucible-kueue` over in-cluster HTTPS is therefore required for
`kubectl`, `helm`, and Kustomize access to the guest API proxy.

Setting `tls = true` under `[kueue]` in the deploy profile switches the rendered Service URL to
`https://crucible-kueue.<namespace>.svc.cluster.local:8850` and requires `cert-manager`
(`cert-manager.io/v1`) in each served cluster.

### Certificate chain and hot-reload

`crucible deploy render --kueue` emits four cert-manager resources in `[kueue] namespace`:

1. `Issuer/crucible-kueue-selfsigned` — self-signed bootstrap issuer.
2. `Certificate/crucible-kueue-ca` — cluster-internal CA certificate (`isCA: true`, ECDSA P-256),
   stored in `Secret/crucible-kueue-ca`.
3. `Issuer/crucible-kueue-ca` — CA issuer backed by `Secret/crucible-kueue-ca`.
4. `Certificate/crucible-kueue-tls` — serving certificate with SANs
   `crucible-kueue.<namespace>.svc` and `crucible-kueue.<namespace>.svc.cluster.local`, stored in
   `Secret/crucible-kueue-tls`.

`crucible-kueue` mounts `Secret/crucible-kueue-tls` and starts with `--tls-cert` and `--tls-key`.
Its OpenSSL 3 TLS listener watches the certificate and key file mtimes and reloads the `SslAcceptor`
in place on cert-manager renewals without restarting the pod.

### How callers trust the CA

Every caller path trusts `crucible-kueue-ca` automatically when `[kueue] tls = true`:

- **Loop pod and command tasks:** `crucible deploy render` mounts `Secret/crucible-kueue-ca`
  (`items: [{ key: ca.crt, path: ca.crt }]`) at `/etc/crucible-kueue/ca/ca.crt` and sets
  `CRUCIBLE_KUEUE_CA_CERT=/etc/crucible-kueue/ca/ca.crt`. `ShellRunner` forwards
  `CRUCIBLE_KUEUE_CA_CERT` alongside `CRUCIBLE_TASK_SERVERS` even under edition 2 packs with
  `env = []`. Both `crucible-kueue-client` (Rust) and `crucible-kueue` (Python) read
  `CRUCIBLE_KUEUE_CA_CERT` and fall back to `/etc/crucible-kueue/ca/ca.crt` when present.
- **Sandboxed agents (OpenShell):** `crucible openshell-gateway` resolves `CRUCIBLE_KUEUE_CA_CERT`
  (or `/etc/crucible-kueue/ca/ca.crt`) and writes
  `[openshell.supervisor.network] additional_ca_bundle` into `gateway.toml`. The Kubernetes compute
  driver copies the PEM bundle into an immutable ConfigMap in `sandbox_namespace` (requiring
  `configmaps` `create`/`get`/`delete` on `Role/crucible-openshell-gateway-sandbox`) and mounts it
  into every `os-supervisor` pod with `--additional-ca-bundle`.
  - When gateways run in their own pod (`cluster.sandbox_namespace` set), `gateway_pod` forwards
    `CRUCIBLE_KUEUE_CA_CERT` and mounts `ConfigMap/crucible-kueue-ca` (`ca.crt`) from
    `sandbox_namespace`.

## Guest Kubernetes API reverse proxy

`crucible-kueue` exposes four routes on the same HTTPS listener as `/mcp`:

- `/environments/{name}/k8s`
- `/environments/{name}/k8s/{*path}`
- `/namespaces/{namespace}/environments/{name}/k8s`
- `/namespaces/{namespace}/environments/{name}/k8s/{*path}`

Enforcement on every proxied request:

- **Authentication & scope:** `GET` and `HEAD` require `kueue.read`; `POST`, `PUT`, `PATCH`, and
  `DELETE` require `kueue.submit`. Other HTTP methods are refused (`405`).
- **Ownership and host admission:** The caller must own the target `LLMWorkloadEnvironment` (or
  pass a host `SubjectAccessReview` in the environment's namespace) and the environment must be
  `Ready`.
- **Policy guard:** Writes under `/apis/admissionregistration.k8s.io/` targeting any resource whose
  name starts with `crucible-kueue-` (including `ValidatingAdmissionPolicy` and
  `ValidatingAdmissionPolicyBinding`) are refused with `403 Forbidden`.
- **Body bound:** Request bodies are capped at 16 MiB.

## Using environments from a playbook

### Command tasks (`kubectl`, Kustomize, `helm`)

In a playbook command task (Python), use `crucible_kueue.Client` (or `AsyncClient`) and its
`environment_kubeconfig` context manager. It writes a temporary kubeconfig pointing at
`crucible-kueue`'s `/environments/{name}/k8s` proxy with the task's bearer token and CA bundle,
sets `KUBECONFIG` for the `with` block, and removes the file on exit:

```python
import subprocess
import time
from crucible_kueue import Client

client = Client()
env_name = "my-vcluster"

try:
    client.environment_create(name=env_name)
    while not client.environment_get(name=env_name).get("ready"):
        time.sleep(3)

    with client.environment_kubeconfig(env_name):
        # Plain kubectl
        subprocess.run(["kubectl", "get", "namespaces"], check=True)
        # Kustomize overlay
        subprocess.run(["kubectl", "apply", "-k", "manifests/overlay"], check=True)
        # Helm chart
        subprocess.run(
            ["helm", "upgrade", "--install", "my-release", "./chart", "--wait"],
            check=True,
        )
finally:
    client.environment_delete(name=env_name)
```

With edition 2 packs, no extra `env = [...]` entries are needed: `ShellRunner` automatically
forwards `CRUCIBLE_TASK_SERVERS` and `CRUCIBLE_KUEUE_CA_CERT` to command tasks that declare
`kueue` access.

### Sandboxed agent turns

Sandboxed agents (Claude, Codex, OpenCode, Pi) call `crucible-kueue` over MCP through
`os-supervisor` using tools such as `mcp__kueue__whoami`, `mcp__kueue__environment_create`,
`mcp__kueue__environment_get`, `mcp__kueue__environment_apply`, and
`mcp__kueue__environment_delete`. Because `os-supervisor` receives `--additional-ca-bundle`, MCP
tool calls over cert-manager HTTPS work with no per-pack configuration.

### Job results

A Job submitted into an environment with `results` uploads its results directory like a Job on
the host (see the `crucible-kueue` README). It opens the upload at
`<--results-url>/results/upload/<namespace>/<environment>`, then sends its parts to the
`/results/uploads/<id>` that call answers:

- **Token:** the collector's projected service account token is issued by the guest's API server
  (vcluster requests it when it syncs the pod), bound to that environment's upload URL, and lasts
  the environment's longest life plus the upload window.
- **Reachability:** guest DNS does not resolve the host's Services, so the plan passes the
  collector the address the server's Service name resolves to on the host (`--address`); the
  collector connects there and still verifies the certificate for the Service name.
- **Review:** the server reviews the token with the guest's API server, through the guest
  kubeconfig it already holds, and reads the pod and its Job from the guest. A host token, or a
  token bound to another environment, is refused.
- **Quota:** the environment's files count against the namespace it is in.
- **Retention:** the files are kept until the Job is deleted, or the environment is deleted or
  expires. `client.results(..., environment=env_name)` downloads them.

Workload pods in the environment's backing namespace need network access to the
`crucible-kueue` Service on port 8850.

## Lifecycle and automatic teardown

Playbooks should delete environments in a `finally` block via `client.environment_delete(name=...)`.
If a run crashes, is cancelled, or times out before cleanup runs, the controller tracks created
environments as `RunResource` records and reaps any orphaned `LLMWorkloadEnvironment` on run
collection and during `RunResourceSweep`.

## Operator setup checklist

To enable `[kueue] tls = true` on a spoke cluster:

1. **Install `cert-manager`** (`cert-manager.io/v1` CRDs and controller) in the cluster.
2. **Enable TLS in the deploy profile** under `[kueue]`:
   ```toml
   [kueue]
   tls = true
   ```
3. **Render and apply `crucible-kueue`** (creates the cert-manager `Issuer`s, `Certificate`s,
   HTTPS `Deployment`, and `Service`):
   ```bash
   crucible deploy apply --kueue --issuer <CONTROLLER_AGENT_ISSUER> --profile <profile.toml>
   ```
4. **Mirror the public CA into `sandbox_namespace`** (when using isolated OpenShell gateways):
   ```bash
   kubectl -n crucible-system get secret crucible-kueue-ca -o jsonpath='{.data.ca\.crt}' \
     | base64 -d \
     | kubectl -n crucible-sandboxes create configmap crucible-kueue-ca \
         --from-file=ca.crt=/dev/stdin --dry-run=client -o yaml \
     | kubectl apply -f -
   ```
5. **Apply the updated sandbox RBAC** (`crucible deploy render` includes `configmaps`
   `create`/`get`/`delete` on `Role/crucible-openshell-gateway-sandbox` in `sandbox_namespace`).
