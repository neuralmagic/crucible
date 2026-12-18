#!/usr/bin/env bash
set -euo pipefail

# Reproducible end-to-end Agent Substrate (v0.0.9) spike harness on kind.
#
# Usage:
#   scripts/substrate-kind-e2e.sh            # cluster + Substrate + live ateapi gRPC round-trip
#   scripts/substrate-kind-e2e.sh --serve    # also boot standalone controller on 127.0.0.1:8879
#   scripts/substrate-kind-e2e.sh --teardown # delete the kind cluster and temp state

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CLUSTER="${SUBSTRATE_KIND_CLUSTER:-crucible-substrate-spike}"
KUBECONFIG_PATH="${SUBSTRATE_KUBECONFIG:-/tmp/substrate-spike-kubeconfig}"
NAMESPACE="${SUBSTRATE_ATESPACE:-crucible-spike}"
SUBSTRATE_VERSION="${SUBSTRATE_VERSION:-0.0.9}"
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

if ! kind get clusters | grep -qx "$CLUSTER"; then
  kind create cluster --name "$CLUSTER" --kubeconfig "$KUBECONFIG_PATH" --wait 120s
else
  kind export kubeconfig --name "$CLUSTER" --kubeconfig "$KUBECONFIG_PATH"
fi

helm upgrade --install substrate-crds \
  oci://ghcr.io/kagent-dev/substrate/helm/substrate-crds \
  --version "$SUBSTRATE_VERSION" \
  --namespace ate-system --create-namespace --wait

helm upgrade --install substrate \
  oci://ghcr.io/kagent-dev/substrate/helm/substrate \
  --version "$SUBSTRATE_VERSION" \
  --namespace ate-system --wait --timeout 5m

kubectl create namespace "$NAMESPACE" --dry-run=client -o yaml | kubectl apply -f -

cat <<EOF | kubectl apply -f -
apiVersion: ate.dev/v1alpha1
kind: WorkerPool
metadata:
  name: crucible-workers
  namespace: ${NAMESPACE}
spec:
  ateomImage: ghcr.io/kagent-dev/substrate/ateom-gvisor:v${SUBSTRATE_VERSION}
  replicas: 2
  sandboxClass: gvisor
---
apiVersion: ate.dev/v1alpha1
kind: ActorTemplate
metadata:
  name: crucible-smoke
  namespace: ${NAMESPACE}
spec:
  pauseImage: registry.k8s.io/pause:3.10.2@sha256:f548e0e8e3dc1896ca956272154dde3314e8cc4fde0a57577ee9fa1c63f5baf4
  sandboxClass: gvisor
  snapshotsConfig:
    location: s3://ate-snapshots/${NAMESPACE}
    onPause: Full
    onCommit: Full
  containers:
    - name: agent
      image: docker.io/library/busybox:1.36@sha256:6d9ac9237a84afe1516540f40a0fafdc86859b2141954b4d643af7066d598b74
      command: ["sh", "-c", "sleep 3600"]
EOF

kubectl rollout status deployment/crucible-workers-deployment -n "$NAMESPACE" --timeout=120s
kubectl get cm ateapi-ca -n ate-system -o jsonpath='{.data.ca\.crt}' > "$CA_FILE"
kubectl create token default -n "$NAMESPACE" --audience api.ate-system.svc > "$TOKEN_FILE"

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

curl -fsS -X POST "http://127.0.0.1:${CTRL_PORT}/api/providers" \
  -H 'content-type: application/json' \
  -d '{
    "id": "ai-enmaas",
    "display_name": "EnMaaS",
    "kind": "custom",
    "protocol": "chat_completions",
    "endpoint": "https://api.enmaas.devshift.net/v1",
    "harness": "pi",
    "default_model": "rits/zai-org/glm-5-3",
    "models": [
      "rits/zai-org/glm-5-3",
      "rits/deepseek-ai/DeepSeek-V4.1-Flash-1017",
      "rits/meta-models/Muse-Spark-Open-816B-A42B-NVFP4"
    ]
  }' >/dev/null || true

curl -fsS -X PUT "http://127.0.0.1:${CTRL_PORT}/api/config/dispatch-defaults" \
  -H 'content-type: application/json' \
  -d '{
    "scope_kind": "platform",
    "scope_ref": "",
    "role": "agent",
    "provider": "ai-enmaas",
    "model": "rits/zai-org/glm-5-3"
  }' >/dev/null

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
