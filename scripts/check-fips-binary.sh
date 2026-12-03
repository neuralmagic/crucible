#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 1 ]; then
    echo "usage: $0 <elf-binary> [<elf-binary> ...]" >&2
    exit 2
fi

FORBIDDEN_SYMBOLS='aws_lc_|ring_core_|BORINGSSL_bcm_power_on_self_test'
failed=0

for bin in "$@"; do
    if [ ! -f "$bin" ]; then
        echo "FAIL: $bin: file not found" >&2
        failed=1
        continue
    fi

    if ldd "$bin" | grep -q "not found"; then
        echo "FAIL: $bin: unresolved shared libraries" >&2
        ldd "$bin" | grep "not found" >&2
        failed=1
    fi

    needed="$(readelf -d "$bin" | grep '(NEEDED)' || true)"
    for lib in libcrypto.so.3 libssl.so.3; do
        if ! printf '%s\n' "$needed" | grep -q "$lib"; then
            echo "FAIL: $bin: missing dynamic dependency on $lib" >&2
            failed=1
        fi
    done

    if nm -a "$bin" 2>/dev/null | grep -Eq "$FORBIDDEN_SYMBOLS"; then
        echo "FAIL: $bin: forbidden bundled crypto symbols found" >&2
        nm -a "$bin" 2>/dev/null | grep -E "$FORBIDDEN_SYMBOLS" | head -n 20 >&2
        failed=1
    fi

    if [ "$failed" -eq 0 ]; then
        echo "OK: $bin (dynamically linked to libcrypto.so.3 + libssl.so.3, zero aws-lc/ring symbols)"
    fi
done

exit "$failed"
