# crucible-controller

Upstream Helm chart for `crucible-controller`: the Postgres-backed playbook and agent control plane,
HTTP API, embedded UI, and hosted MCP server.

Per-run loop pods, `crucible-kueue`, `buildit-cache`, and SPIRE resources are rendered from a deploy
profile by `crucible deploy render`.

## Install

```sh
kubectl -n crucible create secret generic crucible-database --from-literal=DATABASE_URL=postgres://...
kubectl -n crucible create secret generic crucible-api-token --from-literal=token=$(openssl rand -hex 32)

helm upgrade --install crucible-controller deploy/charts/crucible-controller \
  --namespace crucible --create-namespace \
  --set image.digest=sha256:... \
  --set database.existingSecret=crucible-database \
  --set secrets.apiToken.existingSecret=crucible-api-token \
  --set controller.podNamespace=crucible-loops
```

See [values.yaml](values.yaml) for native OIDC (`auth`), agent/people token issuer (`agentAuth`),
external call integrations (`calls`), CloudNativePG Postgres (`database.cnpg`), embedded HashiCorp
Vault (`vault`) / Vault Secrets Operator (`controller.vault`), OpenShift Routes (`route`,
`apiRoute`, `externalRoute`), Ingress (`ingress`), and webhooks (`webhooks`).

## Tests

```sh
deploy/charts/crucible-controller/tests/render-golden.sh
```
