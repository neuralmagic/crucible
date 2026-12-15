# crucible-kueue

MCP server (rmcp, streamable HTTP, stateless) that lets agents submit and watch Kueue workloads.
The server holds the Kubernetes credentials. A caller holds an access token naming the Kubernetes
user it acts as (a run's launcher, or a person), and that user's RBAC decides every call. With no
configuration it is crucible's server; [Generic Kueue MCP](#generic-kueue-mcp) runs it for any
cluster with a stock OIDC provider and plain RBAC.

Tools: `whoami`, `queues_list`, `queue_describe`, `hardware_describe`, `workload_plan`,
`workload_submit`, `workload_status`, `workload_list`, `workload_logs`, `workload_results`,
`workload_stop`, `workload_resume`, `workload_scale`, `workload_delete`, `environment_create`,
`environment_status`, `environment_apply`, `environment_delete`.

Submittable kinds: batch/v1 Job, ray.io/v1 RayJob, leaderworkerset.x-k8s.io/v1 LeaderWorkerSet,
apps/v1 Deployment, apps/v1 StatefulSet, jobset.x-k8s.io/v1alpha2 JobSet, kubeflow.org/v1
PyTorchJob, serving.kserve.io/v1alpha2 LLMInferenceService; `whoami` lists those the cluster installs. An object's pods are found through its own
selector or its controller's pod labels, so a workload made by kubectl or a pipeline reads the
same as one this server made. Kueue admits a Deployment pod by pod (it can run
partially admitted and scale freely) and everything else all or nothing; a StatefulSet scales only
to or from zero. Stop/resume deactivates the Kueue Workload for batch kinds and scales
Deployments and StatefulSets to zero and back.

An LLMInferenceService (KServe's llm-d serving, prefill/decode included) has no Kueue
integration: the server puts the queue label on its decode (`spec.labels`) and prefill
(`spec.prefill.labels`) pods, and Kueue's pod integration admits each pod. Its router is the
cluster's preset (`scheduler`, `route` and `gateway` empty), its model is `hf://` or `pvc://`
(the caller must be able to read the claim), it takes no worker (multi-node) or scaling block, and
labels and annotations in the KServe, llm-d and OpenDataHub domains are refused. Its pods keep the
service account token mounted: they run as the account KServe creates for the object, whose role reads
only pods and InferencePools, and KServe's routing sidecar needs it. It serves through
its Gateway route, so `expose` is refused; `workload_status` reports it `ready` once KServe's
`Ready` condition holds and every decode and prefill replica is ready and admitted. It cannot be
stopped, only deleted. A batch workload that sets no
`activeDeadlineSeconds` gets 24 hours, and one that sets no `ttlSecondsAfterFinished` is deleted an
hour after it finishes (a RayJob only when `shutdownAfterJobFinishes` is true, the only case
KubeRay accepts a TTL; a JobSet's deadline goes on each replicated Job, a PyTorchJob's on its
`runPolicy`). Both defaults are flags. `workload_plan` and `workload_submit` report that TTL as
`finished_retention_seconds`; past it the object, its pods, logs and task are gone.

`cancel_with_run` is an optional boolean on both `workload_plan` and `workload_submit`,
false by default. Set it to true in both calls to bind the workload's lifetime to its
controller run. It is included in the plan hash and stamps
`crucible.dev/cancel-with-run=true`; manifests cannot set this reserved label directly.
Only run identities outside an environment may opt in; authorization also requires
permission to delete the named workload. Environments already have their
own run cleanup.

The controller deletes opted-in workloads on run cancellation or completion and sweeps
orphans after a missed teardown. This applies to every supported kind, including Job and
JobSet, and deletes completed workloads too: collect results before the run ends.
Independent workloads and workloads owned by people are untouched. Cleanup uses UID and
resource-version preconditions and retries failures through the orphan sweep.

Deploy the updated controller and render/apply the Kueue deployment (`crucible deploy apply --kueue`) RBAC before relying on this policy.
The `crucible-kueue-workloads-reaper` Role grants configured `sandbox_readers` get/list/delete
on supported kinds only in `[kueue] workload_namespaces`; Kubernetes RBAC cannot restrict
these verbs by label. The cleanup library enforces manager, run owner, run ID, and opt-in
labels. A standalone Kueue server stamps the policy but needs an external run-lifecycle
reaper. Controller deployments use the default `crucible.dev` domain and `crucible-kueue`
manager.

Planning or submitting a workload that already exists with the same plan hash answers as the
first time did (`dry_run: "already submitted with this plan"`, `submitted: false`), so a retried
caller can run plan then submit again. One of that name with other content is refused.

`workload_plan` and `workload_submit` take `expose`, a list of up to eight ports of a Job,
Deployment, StatefulSet or LeaderWorkerSet. The server creates a ClusterIP Service of the
workload's name for them, selecting the pods by the `workload` label it stamps (a
LeaderWorkerSet's leaders only) and owned by the workload, so deleting the workload deletes it.
Plan, submit and `workload_status` answer `service`: its `name`, its `host`
(`<name>.<namespace>.svc.<cluster domain>`) and `ports`. The ports are part of the plan hash. A
Service of that name that is not the workload's refuses the submit. A RayJob, JobSet or
PyTorchJob is refused: its controller makes its own Services.

When the server tunnels exposed workloads (`--expose-mode tunnel`, the crucible backend), the
Service serves the tunnel port and the exposed ports both, and a NetworkPolicy of the workload's
name, owned like the Service, decides who reaches which: anyone the tunnel port, whose SPIRE mTLS
admits only the run's loop pod; the run's own workloads in the namespace (its `run-id` label) the
exposed ports, directly at `host`; and the workload's pods each other, on any port. So a run's
eval or benchmark Job reaches the server it exposed with no proxy, and nothing else in the cluster
reaches its ports, its pods' addresses included. `service` says so in `connect_via` (the loop pod
and its sandboxes) and `direct_from`. The cluster's network plugin must enforce NetworkPolicy.

A server that must not outlive a time limit is a Job with `expose`: `activeDeadlineSeconds` ends
it, and `ttlSecondsAfterFinished` deletes it and its Service. A Deployment has neither field.

Every tool answers JSON text with a `status`: `ok`, `refused`, `rejected`, `not_found`, `error`,
or `failed` (a completed task whose workload failed). Anything but `ok` is a tool result with
`isError: true` and a `retryable` flag (an admission webhook's refusal, a 5xx, or an API server
that did not answer). The auth guard answers a refused tool call the same way.

`workload_status` answers a summary by default: phase, reason, queue position and a fresh fit
estimate while pending, pod counts by state, up to five pods with problems (stuck, failed,
restarted, unschedulable) with their exit code and termination message, recent events of the
object, its Workloads and those pods, and a `next_action`. `detail: "full"` adds every
Workload's conditions, the object's full status and every pod with its role and the image and
digest each container runs. A caller whose Kubernetes user
may not `get` and `list` Kueue Workloads, pods or events in the namespace gets the report
without that part, and `omitted` says which parts were left out and why. `until`
(`admitted`/`running`/`ready`/`finished`) waits on the server for up to `timeout_seconds` (max
50) and stops early once the workload settles short of it or a pod is stuck.

`workload_logs` shares a byte budget (16 KiB by default, `max_bytes` up to 1 MiB) across at most
four pods, failed ones first, then a RayJob's head and submitter or a LeaderWorkerSet's leader.
Each pod keeps the end of its log; `truncated` and `bytes_omitted` say what was cut. `grep`,
`since_seconds` and `since_time` narrow it first, and `timestamps` starts each line with the time
it was written. `follow_seconds` (max 50) keeps every selected pod's log open that long and
answers what was written by then, so a pod that crashes and is deleted during the call is read to
its end. A caller that repeats the call with `since_time` set to the last time it saw reads a log
as it is written.

To read one pod's whole log, name `pod` (and `container`, or its default container is read) and
pass `offset: 0`; the answer holds `max_bytes` of the log from that byte, `next_offset` to pass
next, and `eof`, with the log's `size` once it is reached. Pages end on a character boundary.
`previous`, `since_time` and `timestamps` apply; `grep`, `tail_lines`, `since_seconds` and
`follow_seconds` are refused with it. The Kubernetes log API reads only from a log's start, so
each page reads and skips the bytes before `offset`.

`workload_plan` and `workload_submit` take `results`, an absolute directory path in a Job's
containers. The server mounts an `emptyDir` there in each of them and adds a `crucible-results`
sidecar (an init container that restarts always, Kubernetes 1.29 and later) running this
server's image as `crucible-kueue collect`, with a projected service account token whose audience
is the server's upload URL. When the Job's containers exit, passed or failed, the kubelet stops
the sidecar, which then uploads the directory in parts:

1. `POST <--results-url>/results/upload` with a JSON manifest listing every file opens an upload
   and answers its id, its `location` (`/results/uploads/<id>`) and its part size (8 MiB, larger
   only past 10,000 parts).
2. `PUT <location>/<n>` sends part `n` of the gzipped tar with its SHA-256 in
   `x-crucible-sha256`. The server keeps a part only when the digest matches, so a part that
   fails or breaks off is sent again alone.
3. `POST <location>` with the part count and the whole archive's SHA-256 completes the multipart
   upload in the bucket, reads the archive back to check it against the manifest (every file, in
   order, at its size, no path leaving the directory, nothing after the gzip trailer) and the
   digest, and only then records it collected. A damaged archive is deleted and recorded as
   failed. `DELETE <location>` aborts an upload.

The sidecar retries transport errors, 5xx (507 included), 408 and 429 with backoff within
`--results-upload-seconds` (default 600), and opens a new upload if the server lost its one.
The pod keeps its GPUs while it uploads. The pod's `terminationGracePeriodSeconds` becomes its
own (30 when unset) plus that window and 30 seconds. When the pod is deleted (`workload_stop`,
preemption, the Job's deletion), the kubelet sends SIGTERM to the Job's containers, stops the
sidecar once they exit, and kills whatever still runs when the grace period ends; a sidecar it
stops at that point gets 2 seconds. A container that exits within its own grace period leaves the
whole window; one that ignores SIGTERM leaves none, and its files are lost. Kubernetes has no
per-container grace period. The additions are in the plan's
`server_changes`, its requests (10m CPU, 32Mi) and its hash. The sidecar runs as the first
container's `runAsUser` and `runAsGroup` when the manifest sets them. Any other kind is refused.

The server opens an upload only for the pod its token was issued to: a TokenReview against the
server's audience names the pod, which must be live, carry the collector and belong to a Job
planned with results in a served namespace. Parts and the finishing call need the same token, or
one the same pod was issued since. The server refuses files totalling more than
`--results-max-bytes` (default 8 GiB) with HTTP 413. It answers 507 while the namespace's
archives, its environments' and the room its open uploads reserve would pass
`--results-namespace-max-bytes` (default 32 GiB); it counts them by listing the bucket when an
upload opens, so there is no second record of usage to drift. It stores the archive in an
S3-compatible bucket (`--results-bucket s3://bucket[/prefix]`, or `--results-store <dir>` for
local dev) under namespace, Job, Job uid and pod. Once a pod's files are collected nothing
replaces them: the record naming them is written only if absent (`If-None-Match: *`), opening
another upload answers its receipt, and a later failure is not recorded over them. A file the
sidecar's user cannot read, or a directory nested more than 64 deep, is listed in `unread` with
the reason. The store keeps a Job's files until the Job is deleted, by `workload_delete` or its
`ttlSecondsAfterFinished`; a sweep every five minutes removes those of Jobs that are gone or
were recreated, and aborts uploads opened longer ago than the upload window and its margin.

The server needs `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject`, `s3:AbortMultipartUpload` and
`s3:ListBucket` on the bucket, with credentials from the standard AWS chain (`AWS_ENDPOINT_URL`
for Ceph RGW, SeaweedFS, MinIO and other S3-compatible servers). The bucket must honor
`If-None-Match` on PUT (AWS S3, MinIO, SeaweedFS and recent Ceph RGW do). Add a lifecycle rule
that aborts incomplete multipart uploads after a day, for uploads whose record the server lost.

A Job in an environment collects the same way. Its sidecar uploads to
`<--results-url>/results/upload/<namespace>/<environment>`, with a token the guest's API server
issues for that URL; the guest's DNS knows none of the host's Services, so the plan also gives it
the address the server's host resolves to (`--address`), and the token lasts the environment's
longest life. The server reviews the token with the guest's API server and reads the pod and Job
from the guest, so a token from the host or from another environment is refused. The files are
kept until the Job is deleted, or its environment is deleted or expires.

`workload_results` answers `state` (`collected`, `pending` until the Job's containers exit,
`refused` over the limit, or `failed`) from the Job's newest pod or the one `pod` names, and
`files` (4096 a page from `files_offset`; `file_count` and `next_files_offset` say what is
left), `unread`, `total_bytes`, and once collected `sha256`, `archive_bytes` and `download`. It
needs the `pods/log` access `workload_logs` uses. `paths` or `all` add `contents` within
`max_bytes` (16 KiB by default, at most 16 MiB): UTF-8 files as `text`, others as `base64`; files
past the budget are in `omitted`. `GET /results/<namespace>/<job>/<pod>`, or
`/results/<namespace>/environments/<environment>/<job>/<pod>` (the reply's `download`, relative to
the MCP URL), streams the whole archive with its digest in `x-crucible-sha256`, under
the same token and access check; the client library's `results()` downloads it to disk, checks
the digest, then unpacks every file. `whoami` answers `results_max_bytes` and
`results_namespace_max_bytes`, or null on a server that collects none.

## Environments

An environment is a disposable vcluster for running against a platform
the cluster does not run: its own API server, CRDs and controllers in one host namespace, its pods
on the host's nodes. The server provisions it through the LLMWorkloadEnvironment operator
(`llm.redhat.com/v1alpha1`, mode `VCluster`) and reads the guest's kubeconfig on each call from
the Secret the operator names in the object's status; it never answers it.

Environments are compiled in only with the `environments` cargo feature (off by default): build
the image with `--build-arg FEATURES=environments`, and render `crucible deploy kueue` from a
`crucible` built with `kueue-environments` so the RBAC below is granted. Without the feature the
`environment_*` tools are not served and the workload tools take no `environment`.

- `environment_create {name, queue, duration_seconds}` creates one in the call's namespace; its
  pods are admitted through `queue`'s ClusterQueue. With a concurrency policy loaded, `queue` only
  picks the pool and the ClusterQueue is the run's own bounded one, so an environment's pods
  count against the same run, workflow and team caps as its other workloads. Lifetimes run from
  15 minutes to 12 hours (default 4); the operator deletes it at expiry.
- A run's environment is stored as `<name>-<8 hex digits of its run id's digest>`, and every tool
  takes the plain `name`. One run may hold several under different names, up to
  `--max-environments-per-run` (default 4). A person's is stored under the name given.
- The sandbox's SPIFFE ID is recorded on the object in the actor annotation, as on workloads.
- `environment_status` answers the operator's conditions and expiry, and `ready` once the guest
  answers and the backing namespace holds the operator's LocalQueue `default`. Otherwise
  `problems` says why.
- `environment_apply {name, objects}` server-side applies objects into the guest, in order, any
  kind, stopping at the first refusal.
- `/environments/{name}/k8s` (and `/namespaces/{namespace}/environments/{name}/k8s`) reverse-proxies
  the guest Kubernetes API using the caller's bearer token, ownership check, RBAC review (`get` on
  `llmworkloadenvironments` with `kueue.read` for `GET`/`HEAD`, `update` with `kueue.submit` for
  writes), and guest policy guard, so `kubectl` and `helm` can target the vcluster without the
  guest admin kubeconfig leaving `crucible-kueue`. In Python (`crucible_kueue`),
  `with client.environment_kubeconfig(name):` writes a temporary `KUBECONFIG` pointing at this
  proxy for the duration of the block.
- `environment_delete` deletes one this run created.
- `workload_plan`, `workload_submit`, `workload_status`, `workload_logs`, `workload_results`,
  `workload_scale`, `workload_stop`, `workload_resume` and `workload_delete` take `environment`: the object is in the
  guest's `default` namespace and the queue is the environment's. Queue positions and Kueue
  Workloads are read in the backing namespace. A submit there creates no task, and `expose` is
  refused.
  An `--env-secret` Secret the workload names is copied from the environment's own namespace
  into the guest's `default` namespace on plan (dry run) and submit, labelled as the server's and
  refreshed each time; a guest Secret of that name the server did not make is refused.

The operator labels the backing namespace for the host's Kueue and gives it a LocalQueue `default`,
which Kueue assigns to every synced pod without a queue label, so the guest's pods are admitted and
counted like any other with nothing in the guest cooperating. Before any write into a guest the
server applies one MutatingAdmissionPolicy there, which removes `runAsUser` and `fsGroup` so the
host assigns them and sets `HOME=/tmp` where a container has none. Objects named `crucible-kueue-*`
are refused by `environment_apply`.

A call in an environment is checked on the `llmworkloadenvironments` object: `get` to read, `update`
to act, `create` (and the queue) to create, `delete` to delete. The host needs the operator with its
Kueue integration on.

What the server's service account needs beyond a build without environments:

| Where | Resource | Verbs | Why |
| --- | --- | --- | --- |
| served namespaces | `llmworkloadenvironments.llm.redhat.com` | create, get, list, delete | the environment objects |
| served namespaces | `secrets` | get | the guest kubeconfig the operator publishes beside the environment, and the `--env-secret` Secrets copied into guests |
| cluster-wide | `localqueues`, `workloads` (`kueue.x-k8s.io`) | get, list | backing namespaces are created per environment |
| cluster-wide | `localqueues/pendingworkloads` (`visibility.kueue.x-k8s.io`) | get, list | queue position in a backing namespace |

It creates no namespaces: the operator creates and deletes the backing namespace `env-<object
name>`. Callers need `create`, `get`, `update` and `delete` on `llmworkloadenvironments` in the
namespace. The operator admits only a ClusterQueue named in the landing namespace's
`llm.redhat.com/allowed-cluster-queues` annotation.

## Tasks

The server implements the MCP tasks extension (`io.modelcontextprotocol/tasks`, protocol
2026-07-28) for batch kinds. When a request declares the extension in `_meta`, submitting a Job or
RayJob returns a task with id `<namespace>/<Kind>/<name>/<uid>`; `tasks/get` derives its state from
the cluster on every call and `tasks/cancel` stops the workload. A task completes when Kueue
finishes the Workload (a failed run completes with `isError: true`). Clients without the extension
get a synchronous reply that still carries `task_id`, and poll `workload_status`.

Deployments, StatefulSets and LeaderWorkerSets serve until stopped, so they are never tasks: their
submission is answered synchronously, and `workload_status` reports `readiness` (`ready` once every
wanted replica is ready and admitted, never when scaled to zero).

## Tokens

Every caller presents an OAuth access token; there are no static or per-run tenant tokens.
`--run-issuer <issuer>=<jwks uri>` (repeatable) trusts an issuer of runs' tokens (the crucible
controller), `--person-issuer` one of people's tokens (the crucible controller again, or any OIDC
issuer; needs `--kube-authz`), and `--resource` names this server's canonical URLs, one of which a token's `aud`
must name. The issuer decides which kind a token is, never its claims. Every token needs
`kube_user`; its `namespace` claim, if any, is only the default namespace. A run's `run_id` owns
what it creates, its `sub` (the human the run acts for) is stamped on created workloads as
`crucible.dev/launched-by`, and its presenter (`act.sub`, the sandbox) as `crucible.dev/actor`.
`role` and `queues` claims are ignored.

Key sets are fetched over https; `--jwks-ca <pem>` adds CAs for the issuers' hosts, and
`--insecure-jwks-http` allows plain http off loopback for a cluster network you trust.

Every tool and the tasks extension's two methods are declared in
[src/access.rs](src/access.rs) with the scope each needs and, for a token carrying `kube_user`,
the SubjectAccessReviews each needs; anything else is refused. `--kube-authz openshift|token`
decides those reviews and turns on people's tokens; without it a call that needs a review is
refused. `--tool-policy` optionally adds CEL validate and mutate rules over tool arguments. Every
tool takes an optional `namespace`, defaulting to the token's `namespace` claim. Hosts can embed the server with `crucible_kueue::router(client, Options { … })`. The
shipped policy is
[deploy/kueue-policy.toml](deploy/kueue-policy.toml); the auth design and the e2e's configuration
are in [crucible-mcp-auth](../crucible-mcp-auth/README.md).

Any caller who may use a queue can discover its hardware. `hardware_describe` and
`queue_describe` need only `get` or the submit verb (`use`) on the LocalQueue, and
`hardware_describe` reads the nodes behind the queue's flavors with the server's own account, so
no RBAC on nodes is needed: it answers each flavor's node labels and taints, node counts per GPU
product and their accelerator capacity, never node names. `tests/it/http_auth.rs` and
`tests/it/cluster_e2e.rs` hold this.

## Generic Kueue MCP

Nothing in the server needs crucible. For a cluster whose users sign in with an OIDC provider
(Keycloak, Dex, Entra, Okta) and whose namespaces carry ordinary RoleBindings:

```bash
crucible-kueue \
  --person-issuer https://idp.example.com/realms/ml=https://idp.example.com/realms/ml/protocol/openid-connect/certs \
  --resource https://kueue-mcp.example.com/mcp \
  --kube-authz token --user-claim preferred_username --user-prefix 'oidc:' --groups-claim groups \
  --run-id-claim '' --label-domain kueue-mcp.example.com \
  --ownership rbac --allowlist-profile tenant
```

- The provider issues access tokens with `aud` naming the `--resource` URL and scopes
  `kueue.read` (every call) and `kueue.submit` (plan, submit, stop, resume, scale, delete,
  `tasks/cancel`). The server publishes RFC 9728 metadata at
  `/.well-known/oauth-protected-resource/mcp` so MCP clients find the provider.
- `--user-claim` and `--user-prefix` should match the API server's `--oidc-username-claim` and
  `--oidc-username-prefix`, so the user RBAC sees is the one the server reviews. `--kube-authz
  openshift` reads groups from OpenShift Group objects instead of `--groups-claim`.
- Every call is a SubjectAccessReview for that user before the server acts with its own service
  account: `get`/`list` for reads, `use` on the LocalQueue (`--queue-verb get` where roles do not
  grant Kueue's custom verb) and `create` on the kind to submit, `get` on each Secret and
  PersistentVolumeClaim a manifest names, and `update`/`delete` (or the scale subresource) to
  control, and `create` on Services for a submit that exposes ports. A caller's subject that is
  not a label value is sanitized with a hash.
- `--ownership rbac` lets a caller observe and control any workload of a served kind its RBAC
  permits; `workload_list` with `filter: "all"` lists them. `managed` (the default) limits
  control to what this server created for the caller.
- The server's service account needs what [Deploy](#deploy) lists, in each namespace it serves.
  A caller can use the served namespaces (`--namespace`, else every namespace holding a
  LocalQueue) where its RBAC lets it list LocalQueues; `whoami` lists them with their queues. A
  token that names no namespace defaults to the only one, when there is exactly one. A call in a
  namespace the server is not installed in answers `not_found` with that list, never the API
  server's message about the server's own account.

### Configuration

| Flag (env `CRUCIBLE_KUEUE_*`) | Default | Meaning |
|---|---|---|
| `--tls-cert` (`TLS_CERT`) | unset | PEM certificate chain for serving HTTPS; must be set with `--tls-key`. Hot-reloaded on file change |
| `--tls-key` (`TLS_KEY`) | unset | PEM private key for serving HTTPS; must be set with `--tls-cert`. Hot-reloaded on file change |
| `--label-domain` (`LABEL_DOMAIN`) | `crucible.dev` | Domain of the stamped keys: `managed-by`, `run-id`, `launched-by`, `workload`, `plan-hash`, `stopped-replicas`, `actor`, `task-cancelled` |
| `--ownership` (`OWNERSHIP`) | `managed` | `managed` or `rbac` |
| `--allowlist-profile` (`ALLOWLIST_PROFILE`) | `strict` | `strict`, `tenant`, or a TOML file |
| `--env-secret` (`ENV_SECRETS`) | none | Secrets a pod's env may read through `secretKeyRef` (repeat or comma-separate) under a profile that admits no other `secretKeyRef`; one not listed is refused. The caller must still be allowed to `get` it |
| `--user-claim` (`USER_CLAIM`) | `kube_user` | Claim naming the Kubernetes user |
| `--user-prefix` (`USER_PREFIX`) | empty | Prepended to the user claim's value |
| `--groups-claim` (`GROUPS_CLAIM`) | `kube_groups` | Claim listing groups, for `--kube-authz token` |
| `--run-id-claim` (`RUN_ID_CLAIM`) | `run_id` | Claim naming a run in a run issuer's tokens; empty for none |
| `--namespace-claim` (`NAMESPACE_CLAIM`) | `namespace` | Claim naming the default namespace |
| `--queue-verb` (`QUEUE_VERB`) | `use` | LocalQueue verb submitting needs: `use` or `get` |
| `--default-active-deadline` (`DEFAULT_ACTIVE_DEADLINE`) | `86400` | Seconds, or `none` |
| `--default-ttl-after-finished` (`DEFAULT_TTL_AFTER_FINISHED`) | `3600` | Seconds, or `none` |
| `--suspend` (`SUSPEND`) | `true` | Create Jobs, JobSets and PyTorchJobs suspended for Kueue |
| `--namespace` (`NAMESPACES`) | discovered | Namespaces the server is installed in; empty lists LocalQueues cluster-wide to find them |
| `--pull-secret` (`PULL_SECRETS`) | none | Image pull secrets pod templates may name, as `name` or `name=registry` (host or host/path prefix; repeat for more registries). The server adds a secret to any pod whose image is on its registry and lists it in the plan's `server_changes`. With none, `imagePullSecrets` is refused |
| `--run-pull-secrets-namespace` (`RUN_PULL_SECRETS_NAMESPACE`) | unset | The namespace a run issuer's tokens name their run's own pull secrets in, with a `pull_secrets` claim of `name=registry` entries. For a workload whose image is on such a registry the server reads that Secret (it must be a `kubernetes.io/dockerconfigjson` one) and creates a copy named `<workload>-pull-<n>` beside the workload, owned by it. The server's account needs `secrets` get in this namespace and `secrets` create in the served ones. Unset, the claim is ignored. It is always ignored on a person's token |
| `--storage-class` (`STORAGE_CLASSES`) | none | StorageClasses a volume claim template may name (repeat for more). With none, `storageClassName` is refused and every claim takes the cluster's default class |
| `--cluster-domain` (`CLUSTER_DOMAIN`) | `cluster.local` | The cluster's DNS domain, for the host of an exposed workload's Service |
| `--results-image` (`RESULTS_IMAGE`) | unset | An image holding this binary, run as the collector beside a Job planned with `results`. Workload namespaces must be able to pull it; name its pull secret with `--pull-secret name=registry`. Unset, or on a cluster older than Kubernetes 1.29, `results` is refused |
| `--results-max-bytes` (`RESULTS_MAX_BYTES`) | `8589934592` | The most bytes of files collected from one pod. Past it they are listed and not collected |
| `--results-namespace-max-bytes` (`RESULTS_NAMESPACE_MAX_BYTES`) | `34359738368` | The most bytes of results one namespace and its environments hold, counting what open uploads may take. Past it an upload is answered 507 and retries |
| `--results-bucket` (`RESULTS_BUCKET`) | unset | `s3://bucket[/prefix]` uploaded results are kept in; credentials and `AWS_ENDPOINT_URL` come from the standard AWS chain |
| `--accelerator-resource` (`ACCELERATOR_RESOURCES`) | `nvidia.com/gpu`, `nvidia.com/mig-*`, `amd.com/gpu`, `habana.ai/gaudi`, `google.com/tpu` | Resources `hardware_describe` counts; `*` matches a prefix |
| `--accelerator-product-label` (`ACCELERATOR_PRODUCT_LABELS`) | `nvidia.com/gpu.product`, `amd.com/gpu.product-name`, `habana.ai/gaudi.product`, `cloud.google.com/gke-tpu-accelerator` | Node labels naming the product |
| `--accelerator-driver-label` (`ACCELERATOR_DRIVER_LABELS`) | `nvidia.com/cuda.driver-version.full` | Node labels naming the driver version; `hardware_describe` reports each product's `driver_versions` |

The issuer, resource, JWKS, `--kube-authz` and `--tool-policy` flags are described under
[Tokens](#tokens).

### Allowlist profiles

`strict` is crucible's: pod templates may not reach Secrets, volume claims beyond ephemeral ones,
tolerations, priority classes or DRA claims, and every label or annotation under
`kueue.x-k8s.io`, `openshell.ai`, `spiffe.io` and the label domain is reserved. `tenant` adds
`tolerations`, `priorityClassName`, `resourceClaims` and container `resources.claims`, `secret`
and `persistentVolumeClaim` volumes, `secretKeyRef` and `envFrom.secretRef`, and reserves only the
label domain and the queue label, so Kueue's `kueue.x-k8s.io/priority-class` label and the TAS
`kueue.x-k8s.io/podset-required-topology`/`podset-preferred-topology` annotations are the
caller's to set. Both refuse host namespaces and paths, privileged containers and added
capabilities, service accounts and their tokens, `nodeName`, `schedulerName` and
`runtimeClassName`. A refused field's error lists the fields allowed beside it.

`env_secrets` (or `--env-secret`) opens one door in `strict`: an env value from a `secretKeyRef`
naming one of those Secrets, and nothing else that reaches it (no volume, no `envFrom`). A model
token is the usual case: `--env-secret hf-token`, with the caller's RBAC granting `get` on just
that Secret.

A file starts from either and adds or removes entries:

```toml
base = "tenant"

[add]
pod = ["runtimeClassName"]

[remove]
volume_sources = ["persistentVolumeClaim"]
```

The lists are `pod`, `container`, `resources`, `volume_sources`, `projected_sources`,
`env_sources`, `env_from`, `env_secrets`, `reserved_domains`, `allowed_labels` and `allowed_annotations`.
`--tool-policy` tightens further with CEL.

## Deploy

The deploy profile's `[kueue]` table renders the Deployment, Service, ServiceAccount, and RBAC:

```bash
crucible deploy render --kueue --issuer <CONTROLLER_AGENT_ISSUER> --profile <profile.toml>
crucible deploy apply --kueue --issuer <CONTROLLER_AGENT_ISSUER> --profile <profile.toml>
```

The server's identity gets get/list on `clusterqueues`, `resourceflavors`, and `nodes`
cluster-wide; in the workload namespace only, get/list on `localqueues`, get/list/patch on
`workloads`, get/list on `localqueues/pendingworkloads` in `visibility.kueue.x-k8s.io`,
create/get/list/patch/delete on each submittable kind under its own API group, get/create on services and `networkpolicies`, and get/list on pods, `pods/log`, and
events (discovery of the kinds needs no grant); cluster-wide it may also create `subjectaccessreviews` and, with `kube_authz = "openshift"`,
list `groups.user.openshift.io`. The server trusts runs' tokens from `--issuer` (the controller's
`CONTROLLER_AGENT_ISSUER`) with keys from `run_jwks_uri` (default the issuer's
`/.well-known/jwks.json`; a plain-http URI adds `--insecure-jwks-http`), and its `--resource` is
its Service URL. `--allowed-host` is set to the Service DNS name. The image is `docker/Containerfile.kueue`.
With `results_bucket = "s3://bucket[/prefix]"` under `[kueue]` the render also names it as
`--results-image` and passes `--results-bucket`; `results_bucket_secret` names a Secret in the
server's namespace whose keys (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`,
`AWS_ENDPOINT_URL`) become the server's environment. Without a bucket, `results` is refused.

Setting `tls = true` under `[kueue]` switches the Service URL to `https://` and requires
`cert-manager` (`cert-manager.io/v1` CRDs) in the target cluster. The render emits a self-signed
`Issuer` (`crucible-kueue-selfsigned`), a CA `Certificate`/`Issuer` (`crucible-kueue-ca`), and a
serving `Certificate` (`crucible-kueue-tls`), mounts `crucible-kueue-tls` onto `crucible-kueue`
with `--tls-cert`/`--tls-key` and HTTPS probes, and mounts `crucible-kueue-ca` (`ca.crt`) into
loop pods with `CRUCIBLE_KUEUE_CA_CERT` so `crucible-kueue-client`, `kubectl`, and `helm` trust the
serving certificate and send bearer tokens over TLS.

## Test

```bash
cargo test -p crucible-kueue --lib
```

With `CRUCIBLE_TEST_S3_ENDPOINT` set (`just dev-s3` starts one), the results store tests, here
and in `crucible-kueue-client`, keep their files in a bucket on that S3 server instead of a
directory.

Cluster e2e of the server alone (creates and deletes real Jobs; apply
`e2e/kueue/namespace.yaml` first). `CRUCIBLE_KUEUE_E2E_MODE=tenant` runs it as the generic setup
above (people's tokens with `preferred_username`, `tenant`, `rbac`, another label domain):

```bash
CRUCIBLE_KUEUE_E2E_CONTEXT=<ctx> CRUCIBLE_KUEUE_E2E_NAMESPACE=<namespace> \
CRUCIBLE_KUEUE_E2E_QUEUE=crucible-e2e CRUCIBLE_KUEUE_E2E_KUBE_USER=<user> \
CRUCIBLE_KUEUE_E2E_KUBE_GROUPS=<groups> CRUCIBLE_KUEUE_E2E_MODE=crucible|tenant \
cargo test -p crucible-kueue --test it cluster_e2e:: -- --ignored --nocapture
```

The results tests also need `CRUCIBLE_KUEUE_E2E_RESULTS_IMAGE`, an image of this checkout's
`crucible-kueue` the cluster can pull, `CRUCIBLE_KUEUE_E2E_RESULTS_BIND` (the local address the
test's server listens on) and `CRUCIBLE_KUEUE_E2E_RESULTS_URL` (the URL the cluster's pods reach
it at), and the context's identity needs `create` on `tokenreviews`. With them set, the
environment test also collects a guest Job's files.

The crucible suites that drive the controller's agent token endpoint live in crucible-controller
(`cargo test -p crucible-controller --test it kueue_oidc_e2e::` and `--test it kueue_gateway_e2e::`), so
crucible-kueue builds with crucible-mcp-auth as its only workspace dependency. The full path, from
a controller dispatch to a sandboxed agent's Job, is `just kueue-e2e`.
