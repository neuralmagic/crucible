#!/usr/bin/env bash
set -euo pipefail

# Reproducible end-to-end Agent Substrate (agent-substrate/substrate v1.1.0) harness on kind.
#
# Usage:
#   scripts/substrate-kind-e2e.sh            # cluster + Substrate v1.1.0 + live ateapi round-trip
#   scripts/substrate-kind-e2e.sh --serve    # also boot standalone controller on 127.0.0.1:8879
#   scripts/substrate-kind-e2e.sh --teardown # delete the kind cluster and temp state

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CLUSTER="${SUBSTRATE_KIND_CLUSTER:-crucible-substrate-v1}"
KUBECONFIG_PATH="${SUBSTRATE_KUBECONFIG:-/tmp/substrate-v1-kubeconfig}"
NAMESPACE="${SUBSTRATE_ATESPACE:-crucible-spike}"
SUBSTRATE_REPO="${SUBSTRATE_REPO:-https://github.com/agent-substrate/substrate.git}"
SUBSTRATE_VERSION="${SUBSTRATE_VERSION:-v1.1.0}"
SUBSTRATE_IMAGE_REPO="${SUBSTRATE_IMAGE_REPO:-ghcr.io/agent-substrate/substrate}"
SUBSTRATE_CHECKOUT="${SUBSTRATE_CHECKOUT:-/tmp/agent-substrate-${SUBSTRATE_VERSION}}"
PF_PORT="${SUBSTRATE_ATEAPI_PORT:-28443}"
CTRL_PORT="${SUBSTRATE_CONTROLLER_PORT:-8879}"
HOOKS_PORT="${SUBSTRATE_HOOKS_PORT:-8880}"
STATE_DIR="${SUBSTRATE_STATE_DIR:-/tmp/crucible-substrate-controller}"
CA_FILE="/tmp/ateapi-ca.pem"
TOKEN_FILE="/tmp/ateapi-token"

MODE="test"
for arg in "$@"; do
  case "$arg" in
    --serve) MODE="serve" ;;
    --teardown) MODE="teardown" ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

export KUBECONFIG="$KUBECONFIG_PATH"

if [[ "$MODE" == "teardown" ]]; then
  KIND_EXPERIMENTAL_PROVIDER="${KIND_EXPERIMENTAL_PROVIDER:-podman}" \
    kind delete cluster --name "$CLUSTER" || true
  rm -rf "$KUBECONFIG_PATH" "$CA_FILE" "$TOKEN_FILE" "$STATE_DIR" /tmp/podman-wrap
  exit 0
fi

# On macOS Podman 5.8+, kind's `podman logs -f` fails against the default journald driver.
if command -v podman >/dev/null 2>&1; then
  mkdir -p /tmp/podman-wrap
  cat <<'WRAP' > /tmp/podman-wrap/podman
#!/bin/sh
if [ "$1" = "run" ]; then
  shift
  exec podman run --log-driver=k8s-file "$@"
fi
exec podman "$@"
WRAP
  sed -i '' "s|exec podman|exec $(command -v podman)|g" /tmp/podman-wrap/podman
  chmod +x /tmp/podman-wrap/podman
  export PATH="/tmp/podman-wrap:$PATH"
  export KIND_EXPERIMENTAL_PROVIDER="${KIND_EXPERIMENTAL_PROVIDER:-podman}"
fi

if [[ ! -d "$SUBSTRATE_CHECKOUT/.git" ]]; then
  git clone --depth 1 --branch "$SUBSTRATE_VERSION" "$SUBSTRATE_REPO" "$SUBSTRATE_CHECKOUT"
fi

if ! kind get clusters | grep -qx "$CLUSTER"; then
  cat <<EOF > /tmp/substrate-kind-config.yaml
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
- role: control-plane
featureGates:
  ClusterTrustBundle: true
  ClusterTrustBundleProjection: true
  PodCertificateRequest: true
runtimeConfig:
  "certificates.k8s.io/v1beta1": "true"
EOF
  kind create cluster --name "$CLUSTER" --config /tmp/substrate-kind-config.yaml --kubeconfig "$KUBECONFIG_PATH" --wait 180s
else
  kind export kubeconfig --name "$CLUSTER" --kubeconfig "$KUBECONFIG_PATH"
fi

(
  cd "$SUBSTRATE_CHECKOUT"
  go run ./cmd/ate-setup deploy ate-system \
    --kind \
    --kubeconfig "$KUBECONFIG_PATH" \
    --context "kind-${CLUSTER}" \
    --sandbox-classes=gvisor \
    --credential-provider='{"name":"k8s.io"}' \
    --ingress-allowed-spiffe-ids="spiffe://cluster.local/ns/ate-system/sa/atenet-client" \
    --image-repo "$SUBSTRATE_IMAGE_REPO" \
    --image-tag "$SUBSTRATE_VERSION" \
    --rollout-timeout 5m
)

kubectl create namespace "$NAMESPACE" --dry-run=client -o yaml | kubectl apply -f -

cat <<EOF | kubectl apply -f -
apiVersion: ate.dev/v1
kind: WorkerPool
metadata:
  name: crucible-workers
  namespace: ${NAMESPACE}
  labels:
    ate.dev/worker-pool: crucible-workers
spec:
  workerImage: ${SUBSTRATE_IMAGE_REPO}/ateworker-gvisor:${SUBSTRATE_VERSION}
  replicas: 2
  sandboxClasses:
    - name: gvisor
  template:
    resources:
      limits:
        cpu: "1"
        memory: 1Gi
      requests:
        cpu: 250m
        memory: 1Gi
EOF

kubectl rollout status deployment/crucible-workers -n "$NAMESPACE" --timeout=180s

(
  cd "$SUBSTRATE_CHECKOUT"
  go run ./cmd/kubectl-ate --kubeconfig "$KUBECONFIG_PATH" --context "kind-${CLUSTER}" \
    create atespace "$NAMESPACE" || true
  cat <<EOF | go run ./cmd/kubectl-ate --kubeconfig "$KUBECONFIG_PATH" --context "kind-${CLUSTER}" \
    create actor-template -f - || true
metadata:
  atespace: ${NAMESPACE}
  name: crucible-smoke
workerSelector:
  matchLabels:
    ate.dev/worker-pool: crucible-workers
containers:
- name: agent
  image: docker.io/library/busybox:1.36@sha256:6d9ac9237a84afe1516540f40a0fafdc86859b2141954b4d643af7066d598b74
  command: ["sh", "-c", "sleep 3600"]
resources:
  limits:
    cpuMillicores: 500
    memoryBytes: 268435456
snapshotConfig:
  preferredFidelity: SNAPSHOT_FIDELITY_MEMORY
EOF
)

kubectl get clustertrustbundle servicedns.podcert.ate.dev:identity:primary-bundle \
  -o jsonpath='{.spec.trustBundle}' > "$CA_FILE"
kubectl create token ate-client -n ate-system --audience api.ate-system.svc > "$TOKEN_FILE"

kubectl port-forward svc/api "${PF_PORT}:443" -n ate-system >/tmp/ateapi-pf.log 2>&1 &
PF_PID=$!
cleanup() {
  if [[ "$MODE" != "serve" ]]; then
    kill "$PF_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT
sleep 2

cd "$ROOT"
CRUCIBLE_ATEAPI_LIVE_ENDPOINT="https://127.0.0.1:${PF_PORT}" \
CRUCIBLE_ATEAPI_LIVE_CA="$CA_FILE" \
CRUCIBLE_ATEAPI_LIVE_TOKEN="$(cat "$TOKEN_FILE")" \
CRUCIBLE_ATEAPI_LIVE_ATESPACE="$NAMESPACE" \
CRUCIBLE_ATEAPI_LIVE_TEMPLATE="crucible-smoke" \
CARGO_INCREMENTAL=0 \
  cargo test -p crucible --lib \
    ateapi::tests::live_ateapi_actor_create_suspend_resume_delete_round_trip \
    -- --ignored --nocapture

if [[ "$MODE" != "serve" ]]; then
  exit 0
fi

CARGO_INCREMENTAL=0 cargo build -p crucible-controller --bin crucible-controller --features embedded-db
mkdir -p "$STATE_DIR"
if [[ ! -f "$STATE_DIR/webhook.key" ]]; then
  openssl rand -base64 32 > "$STATE_DIR/webhook.key"
fi

unset CONTROLLER_API_TOKEN CONTROLLER_OIDC_ISSUER VAULT_ADDR
DATABASE_URL=embedded \
CONTROLLER_STATE_DIR="$STATE_DIR" \
CONTROLLER_API_ADDR="127.0.0.1:${CTRL_PORT}" \
CONTROLLER_HOOKS_ADDR="127.0.0.1:${HOOKS_PORT}" \
CONTROLLER_HOOKS_PUBLIC_URL="http://127.0.0.1:${HOOKS_PORT}" \
CONTROLLER_WEBHOOK_KEY_FILE="$STATE_DIR/webhook.key" \
CONTROLLER_DEV_IDENTITY="${USER}" \
CONTROLLER_ADMINS="${USER}" \
CONTROLLER_SESSION_SECURE=false \
CONTROLLER_PLAYBOOK_EXECUTOR=substrate \
KUBECONFIG=/dev/null \
CRUCIBLE_SUBSTRATE_ENDPOINT="https://127.0.0.1:${PF_PORT}" \
CRUCIBLE_SUBSTRATE_CA_FILE="$CA_FILE" \
CRUCIBLE_SUBSTRATE_TLS_DOMAIN="api.ate-system.svc" \
CRUCIBLE_SUBSTRATE_TOKEN_FILE="$TOKEN_FILE" \
CRUCIBLE_SUBSTRATE_ATESPACE="$NAMESPACE" \
CRUCIBLE_SUBSTRATE_ACTOR_TEMPLATE="crucible-smoke" \
  "$ROOT/target/debug/crucible-controller" autopilot >/tmp/crucible-substrate-controller.log 2>&1 &
CTRL_PID=$!

for _ in $(seq 1 30); do
  if curl -fsS "http://127.0.0.1:${CTRL_PORT}/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 1
done

if [[ -n "${SUBSTRATE_PROVIDER_ENDPOINT:-}" && -n "${SUBSTRATE_PROVIDER_MODEL:-}" ]]; then
  PROVIDER_ID="${SUBSTRATE_PROVIDER_ID:-custom-model}"
  curl -fsS -X POST "http://127.0.0.1:${CTRL_PORT}/api/providers" \
    -H 'content-type: application/json' \
    -d "{
      \"id\": \"${PROVIDER_ID}\",
      \"display_name\": \"${PROVIDER_ID}\",
      \"kind\": \"custom\",
      \"protocol\": \"chat_completions\",
      \"endpoint\": \"${SUBSTRATE_PROVIDER_ENDPOINT}\",
      \"harness\": \"pi\",
      \"default_model\": \"${SUBSTRATE_PROVIDER_MODEL}\",
      \"models\": [\"${SUBSTRATE_PROVIDER_MODEL}\"]
    }" >/dev/null || true

  curl -fsS -X PUT "http://127.0.0.1:${CTRL_PORT}/api/config/dispatch-defaults" \
    -H 'content-type: application/json' \
    -d "{
      \"scope_kind\": \"platform\",
      \"scope_ref\": \"\",
      \"role\": \"agent\",
      \"provider\": \"${PROVIDER_ID}\",
      \"model\": \"${SUBSTRATE_PROVIDER_MODEL}\"
    }" >/dev/null
fi

if command -v crux >/dev/null 2>&1; then
  crux --config /dev/null --url "http://127.0.0.1:${CTRL_PORT}" \
    draft-create substrate-demo --description "Playbook demo on Agent Substrate" >/dev/null || true
  crux --config /dev/null --url "http://127.0.0.1:${CTRL_PORT}" \
    draft-push substrate-demo examples/playbook --base-version 1 >/dev/null || true
  crux --config /dev/null --url "http://127.0.0.1:${CTRL_PORT}" \
    draft-create human-gate --description "Human approval gate for Substrate hibernate/wake" >/dev/null || true
  crux --config /dev/null --url "http://127.0.0.1:${CTRL_PORT}" \
    draft-push human-gate examples/human-gate --base-version 1 >/dev/null || true
fi

echo "Substrate controller listening at http://127.0.0.1:${CTRL_PORT} (pid ${CTRL_PID}, ateapi port-forward pid ${PF_PID})"
wait "$CTRL_PID"
