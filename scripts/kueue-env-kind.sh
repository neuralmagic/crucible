#!/usr/bin/env bash
# Local kind cluster with Kueue + llm-workload-environment-operator (vCluster mode)
# for running crucible-kueue's environment e2e test locally.
#
# Usage:
#   scripts/kueue-env-kind.sh up    # create/update kind cluster, Kueue, operator, queues, proxy
#   scripts/kueue-env-kind.sh test  # run the environment e2e test against the cluster
#   scripts/kueue-env-kind.sh down  # delete the kind cluster
set -euo pipefail

CLUSTER="${KIND_CLUSTER:-crucible-env-e2e}"
CONTEXT="kind-$CLUSTER"
KUEUE_VERSION="${KUEUE_VERSION:-v0.20.5}"
LWE_REV="${LWE_REV:-510f17cdcf2b090f70c2e2112bc0fc65d0546c0d}"
LWE_REPO="${LWE_REPO:-https://github.com/kylape/llm-workload-environment-operator.git}"
NAMESPACE="${CRUCIBLE_KUEUE_E2E_NAMESPACE:-crucible-e2e}"
QUEUE="${CRUCIBLE_KUEUE_E2E_QUEUE:-crucible-e2e}"
PROXY_PORT="${KUEUE_ENV_PROXY_PORT:-13128}"
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"

up() {
    if ! kind get clusters 2>/dev/null | grep -qx "$CLUSTER"; then
        kind create cluster --name "$CLUSTER" --wait 120s
    fi

    kubectl --context "$CONTEXT" apply --server-side \
        -f "https://github.com/kubernetes-sigs/kueue/releases/download/${KUEUE_VERSION}/manifests.yaml"
    kubectl --context "$CONTEXT" -n kueue-system rollout status deploy/kueue-controller-manager --timeout=300s

    kubectl --context "$CONTEXT" -n kueue-system apply -f - <<'EOF'
apiVersion: v1
kind: ConfigMap
metadata:
  name: kueue-manager-config
  namespace: kueue-system
data:
  controller_manager_config.yaml: |
    apiVersion: config.kueue.x-k8s.io/v1beta2
    kind: Configuration
    health:
      healthProbeBindAddress: :8081
    metrics:
      bindAddress: :8443
    webhook:
      port: 9443
    leaderElection:
      leaderElect: true
      resourceName: c1f6bfd2.kueue.x-k8s.io
    controller:
      groupKindConcurrency:
        Job.batch: 5
        Pod: 5
        Workload.kueue.x-k8s.io: 10
        LocalQueue.kueue.x-k8s.io: 5
        Cohort.kueue.x-k8s.io: 1
        ClusterQueue.kueue.x-k8s.io: 5
        ResourceFlavor.kueue.x-k8s.io: 1
    clientConnection:
      qps: 300
      burst: 500
    manageJobsWithoutQueueName: true
    managedJobsNamespaceSelector:
      matchLabels:
        kueue.x-k8s.io/managed: "true"
    integrations:
      frameworks:
      - "batch/job"
      - "kubeflow.org/mpijob"
      - "ray.io/rayjob"
      - "ray.io/raycluster"
      - "ray.io/rayservice"
      - "jobset.x-k8s.io/jobset"
      - "workload.codeflare.dev/appwrapper"
      - "trainer.kubeflow.org/trainjob"
      - "pod"
      - "deployment"
      - "statefulset"
      - "leaderworkerset.x-k8s.io/leaderworkerset"
EOF
    kubectl --context "$CONTEXT" -n kueue-system rollout restart deploy/kueue-controller-manager
    kubectl --context "$CONTEXT" -n kueue-system rollout status deploy/kueue-controller-manager --timeout=180s

    local work
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' RETURN
    git clone --quiet "$LWE_REPO" "$work/lwe"
    git -C "$work/lwe" checkout --quiet "$LWE_REV"

    local image_args=()
    if [ "$(uname -m)" = "arm64" ] || [ "$(uname -m)" = "aarch64" ]; then
        cat <<'EOF' > "$work/lwe/Dockerfile"
FROM registry.access.redhat.com/ubi9/go-toolset:1.25 AS builder
USER root
WORKDIR /workspace
COPY go.mod go.sum ./
RUN go mod download
COPY . .
RUN GOMAXPROCS=2 GOFLAGS=-p=1 CGO_ENABLED=0 go build -o /manager ./cmd/manager

FROM registry.access.redhat.com/ubi9/ubi-minimal:9.6 AS helm
ARG TARGETARCH
RUN microdnf install -y tar gzip && \
    curl -fsSL -o /tmp/helm.tar.gz "https://get.helm.sh/helm-v3.19.0-linux-${TARGETARCH}.tar.gz" && \
    tar -xzf /tmp/helm.tar.gz -C /tmp && \
    install -m 0755 "/tmp/linux-${TARGETARCH}/helm" /usr/local/bin/helm && \
    mkdir -p /charts && \
    helm pull oci://quay.io/klape/charts/vcluster --version 0.0.1-combined.4 --destination /charts && \
    echo "c4c5f1fc5fd4b6f8e7bad290fcf756825cf5fbc040a18077ba86e689ed771c59  /charts/vcluster-0.0.1-combined.4.tgz" | sha256sum -c -

FROM registry.access.redhat.com/ubi9/ubi-micro:9.6
WORKDIR /
COPY --from=builder /manager /manager
COPY --from=helm /usr/local/bin/helm /helm
COPY --from=helm /charts/vcluster-0.0.1-combined.4.tgz /charts/vcluster-0.0.1-combined.4.tgz
USER 65532:65532
ENTRYPOINT ["/manager"]
EOF
        docker build --load -t lwe-operator:local "$work/lwe"
        kind load docker-image lwe-operator:local --name "$CLUSTER"
        image_args=(
            --set image.repository=lwe-operator
            --set image.tag=local
            --set image.digest=
            --set image.pullPolicy=Never
        )
    fi

    helm --kube-context "$CONTEXT" upgrade --install lwe-operator \
        "$work/lwe/charts/llm-workload-environment-operator" \
        -n lwe-system --create-namespace \
        --set platform=coreweave \
        --set kueue.admissionEnabled=true \
        --set kueue.admissionValidationEnabled=true \
        --set-string 'kueue.namespaceLabels.kueue\.x-k8s\.io/managed=true' \
        "${image_args[@]}" \
        --wait --timeout 180s

    kubectl --context "$CONTEXT" apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: ${NAMESPACE}
  labels:
    kueue.x-k8s.io/managed: "true"
  annotations:
    llm.redhat.com/allowed-cluster-queues: "${QUEUE}"
---
apiVersion: kueue.x-k8s.io/v1beta2
kind: ResourceFlavor
metadata:
  name: default
---
apiVersion: kueue.x-k8s.io/v1beta2
kind: ClusterQueue
metadata:
  name: ${QUEUE}
spec:
  namespaceSelector: {}
  resourceGroups:
    - coveredResources: [cpu, memory, ephemeral-storage]
      flavors:
        - name: default
          resources:
            - { name: cpu, nominalQuota: 4 }
            - { name: memory, nominalQuota: 8Gi }
            - { name: ephemeral-storage, nominalQuota: 20Gi }
---
apiVersion: kueue.x-k8s.io/v1beta2
kind: LocalQueue
metadata:
  name: ${QUEUE}
  namespace: ${NAMESPACE}
spec:
  clusterQueue: ${QUEUE}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: crucible-e2e-caller
  namespace: ${NAMESPACE}
rules:
  - apiGroups: ["kueue.x-k8s.io"]
    resources: ["localqueues"]
    verbs: ["get", "list", "use"]
  - apiGroups: ["kueue.x-k8s.io"]
    resources: ["workloads"]
    verbs: ["get", "list", "patch"]
  - apiGroups: ["batch"]
    resources: ["jobs"]
    verbs: ["create", "get", "list", "update", "patch", "delete"]
  - apiGroups: [""]
    resources: ["pods", "pods/log", "events"]
    verbs: ["get", "list"]
  - apiGroups: ["llm.redhat.com"]
    resources: ["llmworkloadenvironments"]
    verbs: ["create", "get", "list", "update", "delete"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: crucible-e2e-caller
  namespace: ${NAMESPACE}
subjects:
  - kind: Group
    name: crucible:runs
    apiGroup: rbac.authorization.k8s.io
roleRef:
  kind: Role
  name: crucible-e2e-caller
  apiGroup: rbac.authorization.k8s.io
---
apiVersion: v1
kind: Namespace
metadata:
  name: crucible-e2e-proxy
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: connect-proxy
  namespace: crucible-e2e-proxy
spec:
  replicas: 1
  selector:
    matchLabels:
      app: connect-proxy
  template:
    metadata:
      labels:
        app: connect-proxy
    spec:
      containers:
        - name: proxy
          image: python:3.12-alpine
          ports:
            - containerPort: 3128
          command: ["python3", "-u", "-c"]
          args:
            - |
              import select, socket, threading
              def relay(a, b):
                  try:
                      while True:
                          r, _, _ = select.select([a, b], [], [], 300)
                          if not r: break
                          for s in r:
                              data = s.recv(65536)
                              if not data: return
                              (b if s is a else a).sendall(data)
                  finally:
                      a.close(); b.close()
              def handle(c):
                  try:
                      req = b""
                      while b"\r\n\r\n" not in req:
                          chunk = c.recv(4096)
                          if not chunk: c.close(); return
                          req += chunk
                      first = req.split(b"\r\n", 1)[0].decode().split()
                      if len(first) < 2 or first[0] != "CONNECT":
                          c.sendall(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n"); c.close(); return
                      host, port = first[1].rsplit(":", 1)
                      up = socket.create_connection((host, int(port)), timeout=15)
                      c.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                      relay(c, up)
                  except Exception as e:
                      try: c.sendall(f"HTTP/1.1 502 Bad Gateway\r\n\r\n{e}".encode())
                      except Exception: pass
                      c.close()
              srv = socket.socket()
              srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
              srv.bind(("0.0.0.0", 3128))
              srv.listen(64)
              while True:
                  c, _ = srv.accept()
                  threading.Thread(target=handle, args=(c,), daemon=True).start()
---
apiVersion: v1
kind: Service
metadata:
  name: connect-proxy
  namespace: crucible-e2e-proxy
spec:
  selector:
    app: connect-proxy
  ports:
    - port: 3128
      targetPort: 3128
EOF
    kubectl --context "$CONTEXT" -n crucible-e2e-proxy rollout status deploy/connect-proxy --timeout=120s
}

run_test() {
    kubectl --context "$CONTEXT" -n crucible-e2e-proxy port-forward svc/connect-proxy "${PROXY_PORT}:3128" >/dev/null 2>&1 &
    local pf_pid=$!
    (
        while true; do
            for row in $(kubectl --context "$CONTEXT" get svc -A -o jsonpath='{range .items[?(@.spec.type=="LoadBalancer")]}{.metadata.namespace}/{.metadata.name}/{.status.loadBalancer.ingress[0].ip}{"\n"}{end}' 2>/dev/null || true); do
                ns=${row%%/*}; rest=${row#*/}; name=${rest%%/*}; ip=${rest#*/}
                if [ -z "$ip" ] && [ -n "$ns" ] && [ -n "$name" ]; then
                    kubectl --context "$CONTEXT" -n "$ns" patch svc "$name" --subresource=status --type=merge \
                        -p '{"status":{"loadBalancer":{"ingress":[{"ip":"10.0.0.1"}]}}}' >/dev/null 2>&1 || true
                fi
            done
            sleep 3
        done
    ) &
    local lb_pid=$!
    trap 'kill "$pf_pid" "$lb_pid" 2>/dev/null || true' EXIT
    sleep 2

    cd "$REPO_ROOT"
    CRUCIBLE_KUEUE_E2E_CONTEXT="$CONTEXT" \
    CRUCIBLE_KUEUE_E2E_NAMESPACE="$NAMESPACE" \
    CRUCIBLE_KUEUE_E2E_QUEUE="$QUEUE" \
    HTTPS_PROXY="http://127.0.0.1:${PROXY_PORT}" \
    NO_PROXY="127.0.0.1,localhost" \
    cargo test -p crucible-kueue --features environments,kube/http-proxy \
        --test it cluster_e2e::a_job_in_an_environment_runs_in_its_guest_and_queues_on_the_host \
        -- --ignored --nocapture
}

down() {
    kind delete cluster --name "$CLUSTER"
}

case "${1:-}" in
    up)   up ;;
    test) run_test ;;
    down) down ;;
    *)
        echo "usage: $0 {up|test|down}" >&2
        exit 2
        ;;
esac
