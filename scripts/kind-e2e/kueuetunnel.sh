# shellcheck shell=bash
# Sourced by scripts/kind-e2e.sh as the kueue-tunnel shard.
#
# Proves SPIRE-backed mTLS tunneling end-to-end on kind:
# 1. Installs SPIRE (with spiffe-csi-driver, spire-controller-manager, OIDC discovery) and Kueue.
# 2. Creates ClusterSPIFFEIDs for loop pods and crucible-kueue workloads.
# 3. Deploys crucible-kueue with --tunnel-trust-domain example.org.
# 4. Runs a playbook whose command task submits an exposed Deployment, verifies plaintext :8000
#    is unreachable, and fetches the nonce over SPIRE mTLS through the loop-pod CONNECT proxy.

KUEUE_NS=crucible-e2e-kueue
WORKLOAD_NS=crucible-e2e-workloads
SANDBOX_NS=crucible-e2e-sandboxes
QUEUE=crucible-e2e
TRUST_DOMAIN=example.org
NONCE=$(openssl rand -hex 12)

Q_HOST=$(host_address) || fail "[KT] no address the kind network reaches the host on"
ISSUER="http://$Q_HOST:$PORT"

command -v helm >/dev/null || fail "[KT] helm is required for the kueue-tunnel shard"

log "[KT] installing SPIRE (trustDomain=$TRUST_DOMAIN) via Helm"
helm repo add spiffe https://spiffe.github.io/helm-charts-hardened/ >/dev/null 2>&1 || true
helm repo update spiffe >/dev/null 2>&1 || true
helm upgrade --install spire-crds spiffe/spire-crds \
    --namespace spire-server --create-namespace --wait --timeout 300s \
    >"$WORK/spire-crds.log" 2>&1 || fail "[KT] installing spire-crds: $(tail -n 20 "$WORK/spire-crds.log")"
helm upgrade --install spire spiffe/spire \
    --namespace spire-server \
    --no-hooks \
    --set global.spire.clusterName=kind \
    --set global.spire.trustDomain="$TRUST_DOMAIN" \
    --set spire-server.controllerManager.enabled=true \
    --set spiffe-oidc-discovery-provider.enabled=true \
    --set spiffe-oidc-discovery-provider.insecureScheme.enabled=true \
    --set spiffe-csi-driver.enabled=true \
    --wait --timeout 300s \
    >"$WORK/spire-install.log" 2>&1 || fail "[KT] installing spire: $(tail -n 20 "$WORK/spire-install.log")"
kubectl -n spire-server rollout status statefulset/spire-server --timeout=180s >/dev/null ||
    fail "[KT] spire-server not ready: $(kubectl -n spire-server get pods -o wide)"
kubectl -n spire-server rollout status daemonset/spire-agent --timeout=180s >/dev/null ||
    fail "[KT] spire-agent not ready: $(kubectl -n spire-server get pods -o wide)"
kubectl -n spire-server rollout status daemonset/spire-spiffe-csi-driver --timeout=180s >/dev/null ||
    fail "[KT] spiffe-csi-driver not ready: $(kubectl -n spire-server get pods -o wide)"
kubectl -n spire-server rollout status deploy/spire-spiffe-oidc-discovery-provider --timeout=180s >/dev/null ||
    fail "[KT] spire-spiffe-oidc-discovery-provider not ready: $(kubectl -n spire-server get pods -o wide)"

SPIRE_CLASS=$(kubectl -n spire-server get cm spire-controller-manager \
    -o jsonpath='{.data.controller-manager-config\.yaml}' 2>/dev/null | awk '/^className:/ {print $2}')
[ -n "$SPIRE_CLASS" ] || fail "[KT] could not read spire-controller-manager className"

log "[KT] applying ClusterSPIFFEIDs (className=$SPIRE_CLASS) for loop pods and Kueue workloads"
kubectl apply -f - <<SPIFFE >/dev/null
apiVersion: spire.spiffe.io/v1alpha1
kind: ClusterSPIFFEID
metadata:
  name: crucible-loop-pods
spec:
  className: $SPIRE_CLASS
  jwtTtl: 5m
  spiffeIDTemplate: "spiffe://{{ .TrustDomain }}/crucible/run/{{ .PodMeta.Name }}"
  namespaceSelector:
    matchLabels:
      kubernetes.io/metadata.name: $NS
  podSelector:
    matchExpressions:
      - key: crucible/run
        operator: Exists
---
apiVersion: spire.spiffe.io/v1alpha1
kind: ClusterSPIFFEID
metadata:
  name: crucible-kueue-workloads
spec:
  className: $SPIRE_CLASS
  spiffeIDTemplate: 'spiffe://{{ .TrustDomain }}/crucible/kueue/{{ .PodMeta.Namespace }}/{{ index .PodMeta.Labels "crucible.dev/run-id" }}/{{ index .PodMeta.Labels "crucible.dev/workload" }}'
  namespaceSelector:
    matchLabels:
      kubernetes.io/metadata.name: $WORKLOAD_NS
  podSelector:
    matchExpressions:
      - key: crucible.dev/workload
        operator: Exists
      - key: crucible.dev/run-id
        operator: Exists
SPIFFE

log "[KT] installing Kueue $KUEUE_VERSION"
curl -fsSL --retry 3 --retry-delay 2 \
    "https://github.com/kubernetes-sigs/kueue/releases/download/$KUEUE_VERSION/manifests.yaml" \
    -o "$WORK/kueue-manifests.yaml" ||
    fail "[KT] downloading Kueue $KUEUE_VERSION manifests"
kubectl apply --server-side -f "$WORK/kueue-manifests.yaml" >"$WORK/kueue-install.log" 2>&1 ||
    fail "[KT] installing Kueue: $(tail -n 20 "$WORK/kueue-install.log")"
kubectl -n kueue-system rollout status deploy/kueue-controller-manager --timeout=300s >/dev/null ||
    fail "[KT] Kueue never became ready: $(kubectl -n kueue-system get pods -o wide)"
KUEUE_API=$(kubectl get crd clusterqueues.kueue.x-k8s.io -o json | jq -r '.spec.versions[] | select(.storage) | .name')

sed "s|$LOOP_IMAGE|$KUEUE_LOOP_IMAGE|g" "$WORK/profile.toml" |
    awk -v url="$ISSUER" -v sbx="$SANDBOX_NS" '{ print } /^\[cluster\]$/ { print "ingest_url = \"" url "\"\nloop_svid = true\nsandbox_namespace = \"" sbx "\"" }' >"$WORK/profile-kt.toml"
kubectl create namespace "$SANDBOX_NS" >/dev/null
kubectl -n "$SANDBOX_NS" create serviceaccount crucible-openshell-gateway >/dev/null
kubectl -n "$SANDBOX_NS" create secret docker-registry crucible-e2e-pull \
    --docker-server="localhost:$REGPORT" --docker-username=x --docker-password=x >/dev/null
cat >>"$WORK/profile-kt.toml" <<PROFILE

[kueue]
image               = "$KUEUE_IMAGE"
cluster             = "hub"
namespace           = "$KUEUE_NS"
workload_namespace  = "$WORKLOAD_NS"
shared_namespaces   = ["$WORKLOAD_NS"]
tunnel_trust_domain = "$TRUST_DOMAIN"
PROFILE

log "[KT] deploying crucible-kueue in $KUEUE_NS with SPIRE tunneling ($TRUST_DOMAIN)"
kubectl create namespace "$KUEUE_NS" >/dev/null
"$BIN/crucible" deploy render --kueue --issuer "$ISSUER" --no-pin --profile "$WORK/profile-kt.toml" \
    >"$WORK/kueue-kt.yaml" 2>"$WORK/kueue-kt-render.log" || fail "[KT] rendering crucible-kueue: $(cat "$WORK/kueue-kt-render.log")"
kubectl apply -f "$WORK/kueue-kt.yaml" >/dev/null

queues_kt() {
    kubectl apply -f - <<QUEUES
apiVersion: kueue.x-k8s.io/$KUEUE_API
kind: ResourceFlavor
metadata:
  name: default
---
apiVersion: kueue.x-k8s.io/$KUEUE_API
kind: ClusterQueue
metadata:
  name: $QUEUE
spec:
  namespaceSelector: {}
  resourceGroups:
    - coveredResources: [cpu, memory]
      flavors:
        - name: default
          resources:
            - { name: cpu, nominalQuota: 4 }
            - { name: memory, nominalQuota: 8Gi }
---
apiVersion: kueue.x-k8s.io/$KUEUE_API
kind: LocalQueue
metadata:
  name: $QUEUE
  namespace: $WORKLOAD_NS
spec:
  clusterQueue: $QUEUE
QUEUES
}
wait_for 120 "Kueue to accept the queues" queues_kt
kubectl -n "$KUEUE_NS" rollout status deploy/crucible-kueue --timeout=300s >/dev/null ||
    fail "[KT] crucible-kueue never became ready: $(kubectl -n "$KUEUE_NS" get pods -o wide; kubectl -n "$KUEUE_NS" logs deploy/crucible-kueue --tail=20 2>&1)"

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$WORK/agent-signing.pem" 2>/dev/null
export CONTROLLER_API_TOKEN="e2e-$(openssl rand -hex 16)"
CONTROLLER_ENV=(CONTROLLER_API_ADDR="0.0.0.0:$PORT" CONTROLLER_DEV_IDENTITY= CONTROLLER_API_TOKEN_IDENTITY=e2e
    CONTROLLER_AGENT_ISSUER="$ISSUER" CONTROLLER_AGENT_SIGNING_KEY_FILE="$WORK/agent-signing.pem"
    CONTROLLER_AGENT_SPIRE="hub=https://oidc-discovery.$TRUST_DOMAIN spiffe://$TRUST_DOMAIN/openshell/gateway/ spire-server/spire-spiffe-oidc-discovery-provider:443"
    POD_NAMESPACE=crucible-e2e-controller)
start_controller "$WORK/profile-kt.toml"

spire_discovered() {
    api GET "/api/agent-clusters"
    jq -e '.[] | select(.cluster == "hub" and .state == "ready")' "$WORK/api.json" >/dev/null 2>&1
}
wait_for 30 "controller to discover hub SPIRE" spire_discovered || {
    api GET "/api/agent-clusters"
    fail "[KT] controller did not discover hub SPIRE: $(cat "$WORK/api.json")"
}

cp -R "$FIX/packs/kueue-tunnel" "$WORK/kt-pack"
sed -i.bak -e "s|@IMAGE@|$KUEUE_LOOP_IMAGE|g" -e "s|@NONCE@|$NONCE|g" -e "s|@QUEUE@|$QUEUE|g" "$WORK/kt-pack/tunnel_probe.py"
rm "$WORK/kt-pack"/*.bak

log "[KT] launching playbook to verify SPIRE mTLS tunnel to exposed Kueue Deployment"
new_draft "$DRAFT-kt" "$WORK/kt-pack"
watch_start KT
launch KT draft-launch "$DRAFT-kt"
settle KT "$KEY"
watch_stop
RUN=$(jq -r '.runs[0].run_id' "$WORK/run-KT.json")
api GET "/api/runs/$RUN/log"
jq -r '.text // empty' "$WORK/api.json" >"$WORK/engine-KT.log"
[ "$STATUS" = "done" ] || fail "[KT] launch ended '$STATUS': $(jq -c '.launch' "$WORK/run-KT.json"); the engine said: $(tail -n 40 "$WORK/engine-KT.log")"
expect_finished KT

# Inspect the Deployment and Service left behind to verify the tunnel sidecar & CSI isolation.
kubectl -n "$WORKLOAD_NS" get deployment task-tunnel-serve -o json >"$WORK/deploy-KT.json" ||
    fail "[KT] Deployment task-tunnel-serve not found"
jq -e '.spec.template.spec.initContainers
    | any(.name == "crucible-tunnel" and .restartPolicy == "Always")' "$WORK/deploy-KT.json" >/dev/null ||
    fail "[KT] Deployment missing crucible-tunnel native sidecar: $(jq -c '.spec.template.spec.initContainers' "$WORK/deploy-KT.json")"
jq -e '.spec.template.spec.containers[0].volumeMounts // []
    | all(.name != "crucible-spiffe-workload-api")' "$WORK/deploy-KT.json" >/dev/null ||
    fail "[KT] User container unexpectedly mounted the SPIFFE CSI volume"
kubectl -n "$WORKLOAD_NS" get service task-tunnel-serve -o json >"$WORK/svc-KT.json" ||
    fail "[KT] Service task-tunnel-serve not found"
jq -e '.spec.ports | length == 1 and .[0].port == 8443 and .[0].name == "tunnel"' "$WORK/svc-KT.json" >/dev/null ||
    fail "[KT] Service did not expose only port 8443: $(jq -c '.spec.ports' "$WORK/svc-KT.json")"

grep '^\[probe\] {' "$WORK/engine-KT.log" | sed 's/^\[probe\] //' >"$WORK/tunnel-KT.json"
jq -e '.tunnel_port == 8443 and .plaintext_blocked == true and .nonce_matched == true and .serving_matched == true' "$WORK/tunnel-KT.json" >/dev/null ||
    fail "[KT] tunnel probe assertions failed: $(cat "$WORK/tunnel-KT.json"); log: $(tail -n 30 "$WORK/engine-KT.log")"

kubectl -n "$WORKLOAD_NS" delete deployment task-tunnel-serve --wait=false >/dev/null || true
pass "[KT] SPIRE mTLS tunnel delivered the nonce over :8443 while plaintext :8000 was blocked and the CSI socket stayed isolated in the sidecar"
stop_controller
