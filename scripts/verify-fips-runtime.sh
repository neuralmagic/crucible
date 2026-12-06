#!/usr/bin/env bash
set -euo pipefail

RUNTIME_IMAGE="${1:?usage: $0 <runtime-image> <controller-image> <buildit-image> <kueue-image>}"
CONTROLLER_IMAGE="${2:?missing controller-image}"
BUILDIT_IMAGE="${3:?missing buildit-image}"
KUEUE_IMAGE="${4:?missing kueue-image}"

CONTAINER_RT="${CONTAINER_RT:-podman}"
if ! command -v "$CONTAINER_RT" >/dev/null 2>&1; then
    CONTAINER_RT=docker
fi

if [ "$(cat /proc/sys/crypto/fips_enabled 2>/dev/null || echo 0)" != "1" ]; then
    echo "FAIL: host kernel is not in FIPS mode (/proc/sys/crypto/fips_enabled != 1)" >&2
    exit 1
fi
echo "OK: host kernel FIPS mode enabled"

"$CONTAINER_RT" run --rm --entrypoint /usr/local/bin/crucible-controller "$CONTROLLER_IMAGE" check-fips
echo "OK: crucible-controller check-fips passed inside $CONTROLLER_IMAGE"

"$CONTAINER_RT" run --rm --entrypoint sh "$RUNTIME_IMAGE" -euc '
    openssl list -providers | grep -qi "name:.*fips" || {
        echo "FAIL: OpenSSL FIPS provider not active in runtime image" >&2
        openssl list -providers >&2
        exit 1
    }
    openssl list -kem-algorithms | grep -qi "ML-KEM-768" || {
        echo "FAIL: OpenSSL 3.5+ ML-KEM-768 not available in runtime image" >&2
        exit 1
    }
    echo "OK: OpenSSL FIPS provider + ML-KEM-768 verified"
'

for img_and_bins in \
    "$RUNTIME_IMAGE|/usr/local/bin/crucible /usr/local/bin/crucible-broker /usr/local/bin/crucible-git /usr/local/bin/buildit" \
    "$CONTROLLER_IMAGE|/usr/local/bin/crucible-controller /usr/local/bin/crux" \
    "$BUILDIT_IMAGE|/usr/local/bin/buildit" \
    "$KUEUE_IMAGE|/usr/local/bin/crucible-kueue"; do
    img="${img_and_bins%%|*}"
    bins="${img_and_bins#*|}"
    if command -v check-payload >/dev/null 2>&1; then
        echo "Running check-payload against $img ..."
        check-payload scan operator --spec "$img"
    else
        echo "NOTE: check-payload not installed on runner; running binary ELF/symbol check for $img"
        tmp="$(mktemp -d)"
        cid="$("$CONTAINER_RT" create "$img")"
        for b in $bins; do
            "$CONTAINER_RT" cp "$cid:$b" "$tmp/$(basename "$b")"
        done
        "$CONTAINER_RT" rm -f "$cid" >/dev/null
        scripts/check-fips-binary.sh "$tmp"/*
        rm -rf "$tmp"
    fi
done

echo "ALL FIPS + PQC RUNTIME CHECKS PASSED"
