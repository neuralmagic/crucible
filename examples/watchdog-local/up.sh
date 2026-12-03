#!/usr/bin/env bash
# Run the watchdog against a real controller on this machine: embedded Postgres, the local
# playbook executor, and a scripted Chat Completions provider. No cluster, no cluster identity,
# no model credential. The first run fails; the watchdog repairs the draft and relaunches it.
#
#   examples/watchdog-local/up.sh            # start, launch, watch; Ctrl-C stops everything
#   examples/watchdog-local/up.sh --once     # run to a terminal state and exit 0 only on pass
#   examples/watchdog-local/up.sh --attach   # launch without one, then attach from the launch
#   examples/watchdog-local/up.sh --no-build # reuse the existing binaries and UI bundle
#
# Set WATCHDOG_PROVIDER_URL and WATCHDOG_MODEL to replace the mock with a real OpenAI-compatible
# endpoint; then the model, not fixed/workflow.star, proposes the repair.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PORT=18870
MOCK_PORT=18999
STATE="$ROOT/examples/watchdog-local/.state"
ONCE=0
BUILD=1
ATTACH=0
DRAFT="watchdog-demo"

while [ $# -gt 0 ]; do
    case "$1" in
        --once) ONCE=1 ;;
        --attach) ATTACH=1 ;;
        --no-build) BUILD=0 ;;
        --port) PORT="$2"; shift ;;
        --mock-port) MOCK_PORT="$2"; shift ;;
        --state) STATE="$2"; shift ;;
        --draft) DRAFT="$2"; shift ;;
        -h|--help)
            sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

BASE="http://127.0.0.1:$PORT"
HOOKS=$((PORT + 1))
BIN="$ROOT/target/debug"
USER="${USER:-$(id -un)}"
PACK="$ROOT/examples/watchdog-local/pack"
UI="$ROOT/crucible-controller/ui/dist"
PROVIDER_ID="watchdog-mock"
PROVIDER_MODEL="mock-repair"
PROVIDER_URL="http://127.0.0.1:$MOCK_PORT/v1"
WATCHDOG_PROMPT="${WATCHDOG_PROMPT:-Keep the single command task; make it print a JSON object.}"
if [ -n "${WATCHDOG_PROVIDER_URL:-}" ]; then
    PROVIDER_ID="watchdog-local"
    PROVIDER_MODEL="${WATCHDOG_MODEL:?set WATCHDOG_MODEL with WATCHDOG_PROVIDER_URL}"
    PROVIDER_URL="$WATCHDOG_PROVIDER_URL"
fi

CONTROLLER_PID=""
MOCK_PID=""
cleanup() {
    [ -n "$CONTROLLER_PID" ] && kill "$CONTROLLER_PID" 2>/dev/null || true
    [ -n "$MOCK_PID" ] && kill "$MOCK_PID" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

if [ "$BUILD" = 1 ]; then
    echo "building the UI, engine, controller, and crux (pass --no-build to skip)"
    (cd "$ROOT/crucible-controller/ui" && bun install --frozen-lockfile && bun run build)
    (cd "$ROOT" && SQLX_OFFLINE=true cargo build -p crucible-controller \
        --features embedded-db,autoresearch --bins)
    (cd "$ROOT" && SQLX_OFFLINE=true cargo build -p crucible --bin crucible)
    (cd "$ROOT" && SQLX_OFFLINE=true cargo build -p crux --bin crux)
fi

case "$STATE" in
    /|"$HOME"|"$ROOT")
        echo "refusing to reset the state directory $STATE" >&2
        exit 2
        ;;
esac
echo "resetting $STATE"
rm -rf "$STATE"
mkdir -p "$STATE"
(umask 077 && head -c 32 /dev/urandom | base64 > "$STATE/webhook.key")

if [ -z "${WATCHDOG_PROVIDER_URL:-}" ]; then
    echo "starting the scripted provider on $PROVIDER_URL"
    python3 -I "$ROOT/examples/watchdog-local/mock_provider.py" --port "$MOCK_PORT" \
        >"$STATE/mock.log" 2>&1 &
    MOCK_PID=$!
    curl -sS --retry 30 --retry-delay 1 --retry-connrefused "$PROVIDER_URL/models" >/dev/null 2>&1
fi

echo "starting the controller on $BASE (embedded Postgres; first start downloads it once)"
local_claude=()
if [ -n "${WATCHDOG_LOCAL_CLAUDE:-}" ]; then
    local_claude=(CONTROLLER_WATCHDOG_LOCAL_CLAUDE="$WATCHDOG_LOCAL_CLAUDE")
fi
env -u CONTROLLER_API_TOKEN -u CONTROLLER_OIDC_ISSUER -u VAULT_ADDR -u CONTROLLER_AUTORESEARCH \
    KUBECONFIG=/dev/null \
    DATABASE_URL=embedded \
    CONTROLLER_API_ADDR="127.0.0.1:$PORT" \
    CONTROLLER_PUBLIC_URL="$BASE" \
    CONTROLLER_HOOKS_ADDR="127.0.0.1:$HOOKS" \
    CONTROLLER_HOOKS_PUBLIC_URL="http://127.0.0.1:$HOOKS" \
    CONTROLLER_WEBHOOK_KEY_FILE="$STATE/webhook.key" \
    CONTROLLER_DEV_IDENTITY="${USER}" \
    CONTROLLER_ADMINS="${USER}" \
    CONTROLLER_SESSION_SECURE=false \
    CONTROLLER_PLAYBOOK_EXECUTOR=local \
    CONTROLLER_SCOPE_EXECUTOR=disabled \
    CONTROLLER_STATE_DIR="$STATE" \
    CONTROLLER_UI_DIR="$UI" \
    CRUCIBLE_BIN="$BIN/crucible" \
    "${local_claude[@]}" \
    RUST_LOG="${RUST_LOG:-info,crucible_controller::playbooks::watchdog=debug}" \
    "$BIN/crucible-controller" autopilot >"$STATE/controller.log" 2>&1 &
CONTROLLER_PID=$!
curl -sS --retry 60 --retry-delay 1 --retry-connrefused "$BASE/api/version" >/dev/null 2>&1

# Register the provider and seed the first, failing draft. crux reads a clean config so a
# developer's own ~/.config/crux (a production URL and key) cannot leak into this run.
CRUX=(env -u CONTROLLER_API_TOKEN CONTROLLER_CONFIG=/dev/null CONTROLLER_URL="$BASE" "$BIN/crux")
provider_json="$STATE/provider.json"
cat >"$provider_json" <<EOF
{
  "id": "$PROVIDER_ID",
  "display_name": "Watchdog local",
  "kind": "custom",
  "models": ["$PROVIDER_MODEL"],
  "default_model": "$PROVIDER_MODEL",
  "endpoint": "$PROVIDER_URL",
  "protocol": "chat_completions"
}
EOF
"${CRUX[@]}" provider-create --file "$provider_json" >/dev/null
"${CRUX[@]}" draft-create "$DRAFT" --description "the watchdog local demo" >/dev/null
"${CRUX[@]}" draft-push "$DRAFT" "$PACK" --base-version 1 >/dev/null

if [ "$ATTACH" = 1 ]; then
    echo "launching $DRAFT without a watchdog (the task sleeps 10s, so there is time to attach)"
    "${CRUX[@]}" draft-launch "$DRAFT" \
        --max-cost 1 --max-time 2m \
        --provider "$PROVIDER_ID" --model "$PROVIDER_MODEL" \
        --json >"$STATE/launch.json"
    KEY=$(python3 - "$STATE/launch.json" <<'PY'
import json
import sys
print(json.load(open(sys.argv[1]))["key"])
PY
)
    echo "attaching a watchdog to the running launch $KEY"
    python3 - "$BASE" "$KEY" "$WATCHDOG_PROMPT" <<'PY'
import json
import sys
import urllib.parse
import urllib.request

base, key, prompt = sys.argv[1], sys.argv[2], sys.argv[3]
body = json.dumps({"max_attempts": 2, "max_cost": 1, "max_time": "10m", "prompt": prompt}).encode()
url = f"{base}/api/playbook-runs/{urllib.parse.quote(key, safe='')}/watchdog"
request = urllib.request.Request(
    url, data=body, method="POST", headers={"content-type": "application/json"}
)
with urllib.request.urlopen(request, timeout=10) as response:
    watchdog = json.load(response)
print(f"attached {watchdog['id']} to {key}")
PY
    echo "launch: $BASE/playbook-runs/$KEY"
else
    echo "launching $DRAFT with a watchdog"
    "${CRUX[@]}" draft-launch "$DRAFT" \
        --max-cost 1 --max-time 2m \
        --provider "$PROVIDER_ID" --model "$PROVIDER_MODEL" \
        --watchdog-cost 1 --watchdog-attempts 2 --watchdog-time 10m \
        --watchdog-prompt "$WATCHDOG_PROMPT" \
        >"$STATE/launch.txt"
fi
echo "studio: $BASE/playbooks/drafts/$DRAFT"
echo "watching the loop (controller log: $STATE/controller.log)"

python3 - "$BASE" "$DRAFT" "$ONCE" <<'PY'
import json
import sys
import time
import urllib.request

base, draft, once = sys.argv[1], sys.argv[2], sys.argv[3] == "1"
url = f"{base}/api/playbook-drafts/{draft}/watchdog"
seen = set()
last_state = None
deadline = time.time() + 300
while time.time() < deadline:
    try:
        with urllib.request.urlopen(url, timeout=10) as response:
            watchdog = json.load(response)
    except Exception as error:  # the controller may still be settling
        print(f"waiting for the panel: {error}")
        time.sleep(1)
        continue
    if watchdog is None:
        time.sleep(1)
        continue
    if watchdog["state"] != last_state:
        print(
            f"state={watchdog['state']} attempts={watchdog['attempts']}"
            f"/{watchdog['max_attempts']} spent=${watchdog['spent_usd']:.2f}"
        )
        last_state = watchdog["state"]
    for line in watchdog.get("activity", []):
        if line["seq"] in seen:
            continue
        seen.add(line["seq"])
        attempt = "" if line.get("attempt") is None else f" (attempt {line['attempt']})"
        print(f"  {line['at'][11:19]} {line['kind']}{attempt}: {line['line']}")
    if not watchdog["active"]:
        terminal = watchdog["state"]
        print(f"finished: {terminal}")
        if terminal == "passed":
            sys.exit(0)
        if terminal in ("exhausted", "failed", "stopped"):
            sys.exit(1 if once else 0)
    time.sleep(1)
print("the watchdog did not finish within 5 minutes")
sys.exit(1)
PY
status=$?

if [ "$ONCE" = 1 ]; then
    exit "$status"
fi
echo "the controller is still up; open the studio to inspect or stop another launch (Ctrl-C to quit)"
wait "$CONTROLLER_PID"
