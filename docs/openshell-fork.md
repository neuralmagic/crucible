# The OpenShell fork

Crucible pins `openshell-core` and `openshell-policy` to a fork,
[`wseaton/OpenShell`](https://github.com/wseaton/OpenShell), branch `crucible/v0.1.11`, instead of
upstream [`nvidia/OpenShell`](https://github.com/nvidia/OpenShell). This page records the
reasons for the fork, so that you do not have to find them in the Git history.

## Reason for the fork

The branch must **rebase without conflicts**. `crucible/v0.1.11` is the upstream release tag
`v0.1.11` with a small stack of commits that Crucible needs. The module docs in
`crucible/src/openshell/mod.rs` give the result: the control-plane boundary is the native
`openshell.v1` gRPC API of the gateway, and the shipped gateway, supervisor, and sandbox
runtime binaries are built from the exact pinned rev.

The pin follows a release tag, not upstream `main`. Upstream v0.1.11 has everything that
Crucible needs from upstream, so the only difference is the fork-only stack below.

## Pin mechanics

There is one rev, and five consumers use it. All of them get it from `Cargo.lock`:

| Mechanism | Where | What it does |
| --- | --- | --- |
| Git dependency | root `Cargo.toml` (`openshell-core` and `openshell-policy`, `rev = "…"`) | The source of truth. `Cargo.lock` records the resolved 40-character rev. |
| `cargo xtask openshell-rev` | `xtask/src/main.rs` | Reads the rev from `Cargo.lock`. CI workflows and `just openshell-rev` call it. |
| `CRUCIBLE_OPENSHELL_REV` | `crucible/build.rs` → `EXPECTED_GATEWAY_REV` in `crucible/src/openshell/grpc.rs` | Puts the rev in the binary. The runtime version check warns on a `+g<sha>` mismatch and fails below `MIN_GATEWAY_VERSION`. |
| Image builds | `.github/workflows/openshell-gateway.yml` | Builds the `openshell-gateway`, `openshell-supervisor`, and `openshell-sandbox` images from the exact pinned rev, with the tag `sha-<rev>`. Loop images copy the gateway binaries from them. `docker.yml` fails immediately if one of the three is missing. |
| Sandbox runtime default | `Cluster::sandbox_runtime_image` in `crucible/src/deploy/profile.rs` | A deploy profile without `sandbox_runtime_image` gets `ghcr.io/neuralmagic/openshell-sandbox:sha-<rev>` for the compiled rev. |

## The divergence ledger

Fork-only commits on `crucible/v0.1.11`, relative to upstream `v0.1.11` (`2b03ec2d`), checked
2026-12-03:

| sha | What | Why crucible needs it | Upstreamable? |
| --- | --- | --- | --- |
| `07a6439f` | `fix(kubernetes): backfill gateway-id only on unlabelled sandboxes`: the shared-mode startup backfill patches `openshell.ai/gateway-id` only on a Sandbox that has no such label. Stock v0.1.11 also relabels a Sandbox that names another gateway | Crucible runs one gateway per run, and several share a sandbox namespace. A gateway that started while another run's sandbox was alive took that sandbox's label, the owning gateway's label-scoped list came back empty, and its reconcile removed the sandbox from the store after the provisioning grace period. File transfer then failed with `sandbox not found` and the agent exited without a verdict | Yes. The change is needed by any deployment with more than one gateway in a namespace |
| `3d6b06d8` | `feat(kubernetes): add an ephemeral sandbox workspace mode`: `workspace_persistence = "ephemeral"` backs a sandbox's `/sandbox` with an `emptyDir` instead of a PersistentVolumeClaim. The default, `pvc`, is unchanged. | The workspace claim takes one StorageClass for the whole gateway. Where the classes are node-local, a sandbox with a node selector, a GPU sandbox for example, cannot schedule on nodes the class does not serve. A Crucible sandbox lives for one turn, so it does not need the claim. Crucible always renders `ephemeral`. | Yes. It is additive and off by default. |
| `02042357` | `feat(kubernetes): answer driver-supplied static hosts in the supervisor`: the kubernetes driver accepts `pod.host_aliases` (hostname to IP) in a sandbox's `driver_config`, validates it, and the network supervisor answers those names before its resolver, with every policy and destination check still applied. Static hosts are driver-supplied, so they answer both name-authorized and IP-constrained lookups, unlike the sandbox's `/etc/hosts` (upstream #4602) | Deployments reach hosts with no public DNS record (`[cluster].host_aliases`); stock v0.1.11 rejects the key, and sandbox egress is resolved by the supervisor, not by pod `hostAliases` | Yes, no upstream PR yet |
| `68470260` | `fix(providers): retry JWT-SVID fetch while registration is pending`: the supervisor retries the Workload API's "no identity issued" with backoff until 10 s after a sandbox's first SVID request, then fails as before. The deadline is kept per sandbox instance. | A new sandbox's first MCP requests can reach the supervisor before the node's SPIRE agent has synced the pod's registration entry. Stock v0.1.11 denies them, and an agent whose MCP client gives up runs the turn without its tools. | Yes. Upstream v0.1.11 brokers provider tokens through the gateway only for shared supervisors (#4732); a dedicated supervisor still makes one Workload API fetch. |
| `492d748f` / `9ec9317e` | `Gate openshell-crypto and rustls behind optional tls feature` (+ v0.1.11 adaptation): gates `openshell-crypto`, `openshell-extension-core`, and `rustls` behind a default `tls` feature on `openshell-core`. | Allows Crucible (`default-features = false`) to depend on `openshell-core` protos and config types without pulling `rustls` or `aws-lc-rs`. | Yes. Default features are unchanged. |

Dropped at this pin, relative to `crucible/v0.1.10`:

- **`798729bb`**, the cherry-pick of `b8b6d6fa` (#6000, `kube-client 5.2.0`). v0.1.11 contains it.

Re-applied by hand at this pin, relative to `crucible/v0.1.9`:

- **Static hosts.** Upstream's proxy now holds the policy DNS service to refresh expired
  mappings (#5650), so the static host resolver became the service's default resolver. The
  policy-address destination check added with Cedar policies (#5006) consults the table too.
  The conflicts were in four files of the network supervisor, mostly against IPv6 policy DNS
  (#5793).
- **JWT-SVID retry.** The per-sandbox token grant state is now `SpiffeTokenGrantResolver`
  (#4732). The retry moved into its `fetch_jwt_svid`.

Re-applied by hand at the `crucible/v0.1.9` pin, relative to `crucible/v0.1.5`:

- **Static hosts.** Upstream rewrote the kubernetes driver's provisioning into one install
  path and split the forward proxy handler, so the commit conflicted in four files and needed
  new call sites updated.
- **Ephemeral workspace.** Two import and startup conflicts in the kubernetes driver.
- **JWT-SVID retry.** Applied cleanly, but its process-wide deadline moved into upstream's
  per-sandbox token grant state.

Dropped at the `crucible/v0.1.5` pin, relative to `crucible/v0.1.2`:

- **`46dcbe04`**, the cherry-pick of `f7273e48` (#3973). v0.1.5 contains it.
- **`aeeecb7d`**, the metadata proxy test fixup. It is part of the static hosts commit.
- **`50978123`**, noyalib 0.0.58. v0.1.5 has noyalib 0.0.53, which RUSTSEC-2026-0333 lists as
  patched.

Dropped at the `crucible/v0.1.2` pin, relative to the previous `crucible/grpc-base` stack:

- **`fix(driver-kubernetes): pin ndots=1 on sandbox pods`.** Not kept. If sandbox DNS lookups
  fail with the separate supervisor pod, it returns as a new ledger row.
- **`feat(providers): add aws credential provider via web identity`** (`bc8342bb`). In v0.1.2,
  the `aws_sts_assume_role` refresh gets credentials from the ambient AWS identity of the
  gateway. Crucible now runs the gateway child as the sandbox read role through the projected
  sts-audience token (`AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE`, IMDS disabled). The
  `aws-s3` provider assumes that same role again, so the trust policy of the role must admit
  the role itself. The loop process keeps the publish role. The gateway does not inherit
  it.

## Changes in v0.1.2 that Crucible adapted to

- Every public request has a `workspace_scope`. `crucible_broker::workspace::scoped` sets the
  `default` workspace on each request. A test that scans the source fails on any request
  without it.
- Provider profiles are import-only. The gateway has no compiled profiles. Crucible ships the
  `google-cloud`, `aws-s3`, and `crucible-broker` profiles from
  `crucible/src/openshell/provider.rs` and imports them before it creates providers.
- `gateway.toml` uses schema version 2 (singular `compute_driver`). The kubernetes driver runs
  the supervisor as a separate pod, so `grpc_endpoint` is the IP of the loop pod (with a
  matching IP SAN in the server certificate). `sandbox_runtime_image` is a new image.
  `allow_driver_config = true` lets the driver configuration of each Crucible sandbox through.
- The sandbox RBAC adds the supervisor pod lifecycle, Services, bootstrap Secrets,
  NetworkPolicies, and admission metadata reads, as in the upstream helm chart.

## Changes in v0.1.3 to v0.1.5 that Crucible adapted to

- The gateway's `bundled-z3` feature is now `vendored-z3` (#3275). `openshell-gateway.yml`
  builds with it.
- `KubernetesComputeConfig` gained `supervisor_otlp_endpoint`, `supervisor_ocsf_export`,
  `supervisor_gateway_name`, `allowed_pod_annotations`, and `allowed_pod_labels`.
- `gateway.toml` sets `config_delivery_mode = "push"` (#4320): the gateway sends policy changes
  over the supervisor session instead of waiting for the supervisor's poll. A supervisor
  without push support keeps polling.

## Changes in v0.1.6 to v0.1.11 that Crucible adapted to

- `KubernetesComputeConfig` gained `supervisor_topology`, `shared_supervisor`,
  `runtime_bootstrap_grace_seconds`, `sandbox_attach_request_timeout_seconds`, and
  `supervisor_runtime_class_name`. `supervisor_otlp` replaces `supervisor_otlp_endpoint` and
  `supervisor_ocsf_export`. Crucible renders none of them.
- `openshell-core` no longer depends on `rustls-pemfile` (#5122), so the RUSTSEC-2025-0134
  exception is gone from `deny.toml`.
- New sandboxes open the control connection from the sandbox to its supervisor (#4656). The
  gateway, supervisor, and sandbox runtime images all come from the pinned rev, so they move
  together.
- v0.1.10 moves to kube 5 (#5646). Crucible was already on kube 5, and its duplicate kube 0.99
  goes away.
- Nothing else in v0.1.10 needs a change. The `KubernetesComputeConfig` field list is unchanged, the
  gateway config keys it adds are optional, and the opt-in for gateway service routing
  (#5672) is a helm chart default that Crucible does not use.
- v0.1.11 launches the Docker and Podman compute drivers as separate subprocess binaries from
  `/usr/libexec/openshell/` (#5914). `openshell-gateway.yml` builds `openshell-driver-docker` and
  `openshell-driver-podman` into `openshell-gateway:sha-<rev>`, and the runtime Containerfiles copy
  `/usr/libexec/openshell/` alongside `openshell-gateway` and `openshell`.

`MIN_GATEWAY_VERSION` in `grpc.rs` is `0.1.5`. Older gateways reject the
`config_delivery_mode` key in `gateway.toml`. The protos from v0.1.2 to v0.1.5 only add.

## Pending upstream contributions

Changes that would remove the fork:

- **Static hosts** (`2c635a67`) and the **ephemeral workspace** (`e3faede2`). When upstream
  merges both, the fork is only a release pin.
- **Upload and download RPCs.** File transfer still uses the `openshell` CLI (SSH-tar over the
  `CreateSshSession` relay of the gateway), because no RPC supports it. This is one of the two
  remaining CLI uses that `crucible/src/openshell/mod.rs` names. With a native upload and
  download RPC, Crucible could remove the CLI from the turn path.

## Maintenance rule

Each pin bump and each new fork commit adds or updates a ledger row above, **in the same PR
that changes `Cargo.lock`**. If this page cannot explain a rev in the lockfile, that is a
bug.

## How to bump the pin

1. **Rebase the fork branch.** Rebase the fork-only stack onto the new upstream tag as a new
   `crucible/<tag>` branch. It must rebase without conflicts. If a commit has conflicts, send
   it upstream or remove it. Push to `wseaton/OpenShell`.
2. **Update the dependency.** Change `rev` for `openshell-core` and `openshell-policy` in the
   root `Cargo.toml`, and let `Cargo.lock` resolve again.
3. **Images build automatically.** A change to `Cargo.lock` starts `openshell-gateway.yml`,
   which builds `openshell-gateway:sha-<rev>`, `openshell-supervisor:sha-<rev>`, and
   `openshell-sandbox:sha-<rev>`. On the first run, `docker.yml` fails until all three images
   exist. Then a retry passes.
4. **The version stamp needs upstream tags.** The gateway gets its version from
   `git describe --tags --long`, and the tags of the fork are old, so the workflow fetches the
   numeric `v*` release tags from `nvidia/OpenShell` before it builds. You do not have to do
   anything, but if the stamp is `0.0.0`, examine this step.
5. **Check the schemas again.** Derive `UPSTREAM_KUBERNETES_COMPUTE_CONFIG_FIELDS` in
   `crucible/src/openshell/gateway.rs` again from the `KubernetesComputeConfig` of the driver,
   and derive the sandbox RBAC from the upstream helm chart.
6. **Update this ledger** (see the rule above). Increase `MIN_GATEWAY_VERSION` in
   `crucible/src/openshell/grpc.rs` if the new pin uses RPCs that older gateways do not
   have.
