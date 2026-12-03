#!/usr/bin/env bash
# Render the chart against test value sets, diff against committed goldens,
# and assert render-time guards fail on invalid configurations.
set -euo pipefail

chart_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$chart_dir"

fail=0

check() {
  local name="$1" golden="$2"
  shift 2
  if ! diff -u "$golden" <(helm template crucible-controller . "$@"); then
    echo "FAIL: $name drifted from $golden" >&2
    fail=1
  else
    echo "ok: $name"
  fi
}

check default      tests/golden/default.yaml
check oidc-routes  tests/golden/oidc-routes.yaml  -f tests/values-oidc-routes.yaml
check vault-spokes tests/golden/vault-spokes.yaml -f tests/values-vault-spokes.yaml
check cnpg-vault   tests/golden/cnpg-vault.yaml   -f tests/values-cnpg-vault.yaml

must_fail() {
  local name="$1" want="$2"
  shift 2
  local out
  if out="$(helm template crucible-controller . "$@" 2>&1)"; then
    echo "FAIL: guard '$name' succeeded unexpectedly" >&2
    fail=1
  elif ! grep -Fq "$want" <<<"$out"; then
    echo "FAIL: guard '$name' failed with unexpected message (wanted '$want'):" >&2
    echo "$out" >&2
    fail=1
  else
    echo "ok: guard '$name'"
  fi
}

must_fail ingress-and-route "mutually exclusive" \
  --set ingress.enabled=true --set ingress.host=a.example.com \
  --set route.enabled=true --set secrets.apiToken.existingSecret=tok

must_fail ingress-no-api-token "requires secrets.apiToken.existingSecret" \
  --set ingress.enabled=true --set ingress.host=a.example.com

must_fail route-no-api-token "requires secrets.apiToken.existingSecret" \
  --set route.enabled=true

must_fail external-route-no-host "requires externalRoute.host" \
  --set externalRoute.enabled=true --set secrets.apiToken.existingSecret=tok

must_fail webhooks-no-external-route "webhooks.enabled requires externalRoute.enabled" \
  --set webhooks.enabled=true

must_fail auth-no-secret "auth.enabled requires auth.existingSecret" \
  --set auth.enabled=true --set auth.oidc.issuerUrl=https://idp.example.com \
  --set auth.oidc.redirectUrl=https://c.example.com/callback

must_fail auth-no-issuer "auth.enabled requires auth.oidc.issuerUrl" \
  --set auth.enabled=true --set auth.existingSecret=oidc \
  --set auth.oidc.redirectUrl=https://c.example.com/callback

must_fail vault-no-addr "controller.vault.enabled requires controller.vault.addr" \
  --set controller.vault.enabled=true

must_fail vault-approle-no-secret "controller.vault.auth=approle requires controller.vault.approle.existingSecret" \
  --set controller.vault.enabled=true --set controller.vault.addr=https://vault.example.com \
  --set controller.vault.approle.roleId=hub

must_fail cnpg-with-existing-secret "mutually exclusive" \
  --set database.cnpg.enabled=true --set database.existingSecret=crucible-database

must_fail cnpg-zero-instances "must be at least 1" \
  --set database.cnpg.enabled=true --set database.cnpg.instances=0

helm lint . >/dev/null
helm lint . -f tests/values-oidc-routes.yaml >/dev/null
helm lint . -f tests/values-vault-spokes.yaml >/dev/null
helm lint . -f tests/values-cnpg-vault.yaml >/dev/null
echo "ok: helm lint"

exit "$fail"
