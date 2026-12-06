#!/usr/bin/env bash
set -euo pipefail

FORBIDDEN='(^|[^a-zA-Z0-9_-])(aws-lc-sys|aws-lc-rs|ring|rustls|tokio-rustls|rustls-webpki|openssl-src|openidconnect|p256|p384|rsa|ed25519-dalek|aes|aes-gcm|secret-service) v'
PACKAGES=(
    crucible
    crucible-controller
    crucible-broker
    forge
    buildit
    crucible-kueue
    crucible-git
    crux
    crucible-lsp
)

failed=0
for pkg in "${PACKAGES[@]}"; do
    tree="$(cargo tree --locked -e normal -p "$pkg")"
    hits="$(printf '%s\n' "$tree" | grep -E "$FORBIDDEN" || true)"
    if [ -n "$hits" ]; then
        echo "FAIL: $pkg pulls forbidden crypto/TLS crates:" >&2
        printf '%s\n' "$hits" | head -n 20 >&2
        failed=1
    fi
done

if [ "$failed" -eq 0 ]; then
    echo "OK: all workspace binaries link system OpenSSL only (zero aws-lc/ring/rustls/openssl-src/openidconnect)"
fi
exit "$failed"
