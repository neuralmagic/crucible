# crucible-podman-kueue

Kueue-compatible MCP server (`rmcp`, Streamable HTTP, stateless) that lets agents and
`crucible-kueue-client` submit, watch, log, and collect results from `batch/v1 Job` and
`apps/v1 Deployment` workloads on remote SSH hosts running Podman's Kubernetes compatibility REST
API (`/v4.0.0/libpod/play/kube`).

## Tools

Exposes the same 14 tools and MCP tasks extension (`tasks/get`, `tasks/cancel`) as `crucible-kueue`:
`whoami`, `queues_list`, `queue_describe`, `hardware_describe`, `workload_plan`, `workload_submit`,
`workload_status`, `workload_list`, `workload_logs`, `workload_results`, `workload_stop`,
`workload_resume`, `workload_scale`, `workload_delete`.

An optional debugging tool, `workload_exec`, is also available when explicitly enabled (`allow_exec = true`
in `config.toml`, default `false`). It requires the dedicated `kueue.exec` OAuth scope, an ACL rule
granting `exec` (or `manage`), and workload ownership.

## Opportunistic Scheduling & `canhazgpu` Awareness

Remote multi-GPU systems are often shared with interactive users. `crucible-podman-kueue` schedules
opportunistically so agent workloads do not collide with interactive use:

- **Live NVIDIA GPU probing (`nvidia-smi`)**: before admitting a GPU workload, every host is probed
  for active compute PIDs and GPU memory usage. Any GPU with an unmanaged process or memory above
  `idle_gpu_memory_mib` (default `512 MiB`) is treated as externally busy and skipped.
- **`canhazgpu` coordination (`gpu_coordinator = "auto" | "canhazgpu" | "probe" | "none"`)**:
  - Inspects `canhazgpu status` and `canhazgpu queue` over SSH.
  - Yields to waiting humans when `yield_to_canhazgpu_queue = true` (default) and `canhazgpu queue`
    is non-empty.
  - Acquires an atomic per-workload lease via `canhazgpu run --nonblock --gpus N -- ...` on a held
    SSH channel, injecting the exact returned GPU indices into Podman via `cdi.k8s.io/<container>`
    annotations and `NVIDIA_VISIBLE_DEVICES`. Closing the channel on completion, stop, delete,
    deadline, or server crash automatically frees only that workload's GPUs.
- **Host headroom**: `reserved_cpu_millicores` and `reserved_memory_bytes` keep CPU/RAM free for
  interactive users.

## Virtual Namespaces

Podman's Kubernetes compatibility API (`play/kube`) has no native `Namespace` isolation object — all pods created against a single `podman.sock` share a flat pod namespace. `crucible-podman-kueue` implements **virtual namespaces** on top of Podman:

- **Naming**: every Podman pod is prefixed as `<namespace>-<workload>` (or `<namespace>-<workload>-<replica>` for `Deployment`s) so different namespaces never collide on workload names.
- **Labels & state**: every pod is stamped with `<label_domain>/namespace=<ns>` and SQLite records are keyed by `<namespace>/<kind>/<name>`.
- **Queue visibility & ACLs**: `[[queues]].namespaces` decides which virtual namespaces expose each queue, and `[[acl]]` enforces per-namespace `read`/`submit`/`manage` access.

**Isolation boundary**: virtual namespaces that share the same `[[hosts]]` entry run under the same rootless Podman Linux user. For OS-level tenant isolation between namespaces, map them to separate queues backed by separate Linux users (separate `podman.sock` instances) or separate hosts.

## Ports (`expose`) Limitation

Publishing container ports via `expose` is **disabled by default** (`allow_expose = false` per
host). Even when enabled via best-effort `hostPort` mapping, NAT, firewalls, or sandbox egress
rules may prevent agents from reaching remote host ports. For serving/benchmarking workloads, run
the load generator beside the server container in the same `Job`/`Pod` manifest.

## Example Configuration

```toml
ownership = "managed"
allowlist_profile = "strict"

[[hosts]]
name = "h100-box-1"
address = "10.0.0.10:22"
user = "podman"
auth = { type = "agent" }
host_key = { type = "known_hosts", path = "/etc/crucible-podman-kueue/known_hosts" }
podman_socket = "/run/user/1000/podman/podman.sock"
gpu_coordinator = "auto"
yield_to_canhazgpu_queue = true
idle_gpu_memory_mib = 512
reserved_cpu_millicores = 4000

[[queues]]
name = "h100-ssh"
namespaces = ["team-a"]
hosts = ["h100-box-1"]
flavor = "h100-80gb"

[[acl]]
users = ["alice"]
namespaces = ["team-a"]
queues = ["h100-ssh"]
verbs = ["read", "submit"]
```

## Deployment Guide

`crucible-podman-kueue` runs in one place (either as an optional Kubernetes add-on beside Crucible, or as a standalone systemd service) and talks to one or more remote GPU hosts over SSH. **No `crucible-podman-kueue` binary needs to be installed on the remote GPU hosts** — they only need Podman's built-in `podman.socket` systemd unit, NVIDIA CDI, and (optionally) `canhazgpu`.

### 1. Remote GPU Host Setup

Run these steps once on each remote GPU host:

1. **Create a dedicated service account** (or use an existing non-root account) with subuid/subgid ranges for rootless Podman:

   ```bash
   sudo useradd --create-home --shell /bin/bash crucible-podman
   sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 crucible-podman
   ```

2. **Generate an SSH keypair** for `crucible-podman-kueue` and install the public key on the remote host:

   ```bash
   ssh-keygen -t ed25519 -N "" -C "crucible-podman-kueue" -f id_ed25519
   # Append id_ed25519.pub to ~crucible-podman/.ssh/authorized_keys (mode 0600, dir 0700).
   ```

   Record the host's SSH public key for strict verification (either `known_hosts` or SHA-256 fingerprint):

   ```bash
   ssh-keyscan -t ed25519 gpu-host.example.com > known_hosts
   ssh-keygen -lf known_hosts
   ```

3. **Enable rootless `podman.socket` with linger** so `/run/user/<uid>/podman/podman.sock` persists without an active login session:

   ```bash
   sudo loginctl enable-linger crucible-podman
   sudo -u crucible-podman XDG_RUNTIME_DIR="/run/user/$(id -u crucible-podman)" \
     systemctl --user enable --now podman.socket
   # Verify the socket path (note the UID for config.toml):
   ls -la "/run/user/$(id -u crucible-podman)/podman/podman.sock"
   ```

4. **Configure NVIDIA CDI** so Podman `play/kube` can attach specific GPU indices (`nvidia.com/gpu=<id>`):

   ```bash
   sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml
   ```

5. **(Optional) Install `canhazgpu`** if the host is shared with interactive users. With `gpu_coordinator = "auto"` (the default), `crucible-podman-kueue` automatically detects `canhazgpu`, reads `canhazgpu status --json` and `canhazgpu queue --json`, yields to waiting humans, and reserves GPUs for each job's `activeDeadlineSeconds`.

### 2. Deploy as an Optional Kubernetes Add-on

1. **Create the namespace, ConfigMap, and SSH Secret**:

   ```bash
   kubectl create namespace crucible-podman-kueue

   kubectl -n crucible-podman-kueue create configmap podman-kueue-config \
     --from-file=config.toml=./config.toml

   kubectl -n crucible-podman-kueue create secret generic podman-ssh-keys \
     --from-file=id_ed25519=./id_ed25519 \
     --from-file=known_hosts=./known_hosts
   ```

   In `config.toml`, point each host's `auth` and `host_key` at the mounted Secret path (`/etc/podman-kueue/ssh`):

   ```toml
   [[hosts]]
   name = "gpu-box-1"
   address = "gpu-host.example.com:22"
   user = "crucible-podman"
   auth = { type = "key_file", path = "/etc/podman-kueue/ssh/id_ed25519" }
   host_key = { type = "known_hosts", path = "/etc/podman-kueue/ssh/known_hosts" }
   podman_socket = "/run/user/1001/podman/podman.sock"
   gpu_coordinator = "auto"
   ```

2. **Add `[podman_kueue]` to your Crucible deploy profile**:

   ```toml
   [podman_kueue]
   image = "quay.io/crucible-ai/crucible-podman-kueue:latest"
   namespace = "crucible-podman-kueue"
   config_configmap = "podman-kueue-config"
   ssh_secret = "podman-ssh-keys"
   state_pvc_size_gib = 1
   ```

3. **Render or apply**:

   ```bash
   crucible deploy render --podman-kueue --issuer <CONTROLLER_AGENT_ISSUER> --profile <profile.toml>
   crucible deploy apply --podman-kueue --issuer <CONTROLLER_AGENT_ISSUER> --profile <profile.toml>
   ```

   The container image is built from `docker/Containerfile.podman-kueue`. The rendered `ServiceAccount` sets `automountServiceAccountToken: false` and needs no Kubernetes RBAC. The SSH Secret is mounted read-only with `0400` permissions.

### 3. Deploy Standalone via systemd

To run `crucible-podman-kueue` directly on a Linux host or bastion instead of in Kubernetes:

```ini
# /etc/systemd/system/crucible-podman-kueue.service
[Unit]
Description=Crucible Podman Kueue MCP Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=crucible-podman-kueue
Group=crucible-podman-kueue
StateDirectory=crucible-podman-kueue
ConfigurationDirectory=crucible-podman-kueue
ExecStart=/usr/local/bin/crucible-podman-kueue \
  --bind 127.0.0.1:8851 \
  --config /etc/crucible-podman-kueue/config.toml \
  --state-db /var/lib/crucible-podman-kueue/state.db \
  --run-issuer https://idp.example.com=https://idp.example.com/.well-known/jwks.json \
  --resource https://podman-kueue.example.com/mcp
Restart=on-failure
RestartSec=5
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
```


### 4. Target-Side mTLS gRPC Agent (When SSH Is Blocked)

If SSH egress/ingress between the control plane and GPU hosts is blocked, run the same binary in `agent` mode as a `systemd` user/system service on each target GPU host. The agent speaks locally to `podman.sock`, `nvidia-smi`, and `canhazgpu` and serves `crucible.podman.v1.HostAgent` over inbound mTLS gRPC (`proto/host_agent.proto`):

```ini
# /etc/systemd/system/crucible-podman-agent.service
[Unit]
Description=Crucible Podman Host Agent (mTLS gRPC)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=crucible-podman
Group=crucible-podman
ExecStart=/usr/local/bin/crucible-podman-kueue agent \
  --bind 0.0.0.0:8443 \
  --podman-socket /run/user/1001/podman/podman.sock \
  --tls-cert /etc/crucible-podman-agent/server.crt \
  --tls-key /etc/crucible-podman-agent/server.key \
  --client-ca /etc/crucible-podman-agent/ca.crt \
  --gpu-coordinator auto
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Then configure the host in `config.toml` with `[hosts.grpc]` instead of SSH credentials:

```toml
[[hosts]]
name = "gpu-box-1"
address = "https://gpu-host.example.com:8443"
gpu_coordinator = "auto"

[hosts.grpc]
ca_cert = "/etc/podman-kueue/tls/ca.crt"
client_cert = "/etc/podman-kueue/tls/client.crt"
client_key = "/etc/podman-kueue/tls/client.key"
```
