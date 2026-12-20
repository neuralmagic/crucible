#!/bin/sh
set -eu
test "$(cat first.out)" = made-by-first
test "$(cat inputs/first/FIRST.txt)" = captured
grep -q '"mode": *"fixed"' "$CRUCIBLE_INPUTS_FILE"
echo '{"ok": true}'
