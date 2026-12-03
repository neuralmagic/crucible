#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KEEP=0
for arg in "$@"; do
  case "$arg" in
    --keep) KEEP=1 ;;
    -h|--help)
      cat <<'EOF'
Usage: scripts/rex-watch-e2e.sh [--keep]

End-to-end local test for client-side dynamic Rex fan-in (`crux rex-watch`):
  1. Starts an isolated local Rex server simulating a live runner pod.
  2. Starts a local controller stub enforcing auth + CSWSH Origin checks on
     /api/runs/{run_id}/rex (and returning 404 on removed /api/rex).
  3. Runs `crux rex-watch`, verifies hosts.json/hosts.lua generation (while
     preserving manual host entries), queries `rex session list` through the
     WebSocket tunnel, verifies local Origin/DNS-rebinding rejection, and
     verifies dynamic teardown when the run ends.

Options:
  --keep   Keep the isolated Rex server and `crux rex-watch` running against
           ~/.local/state/crucible (with live `rex config reload`) until Ctrl+C.
EOF
      exit 0
      ;;
    *)
      echo "unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

if ! command -v rex >/dev/null 2>&1; then
  echo "error: rex binary not found on PATH" >&2
  exit 1
fi
if ! command -v uv >/dev/null 2>&1; then
  echo "error: uv not found on PATH" >&2
  exit 1
fi

CRUX_BIN="${CRUX_BIN:-$ROOT/target/debug/crux}"
if [[ ! -x "$CRUX_BIN" ]]; then
  echo "Building crux..."
  CARGO_INCREMENTAL=0 cargo build --manifest-path "$ROOT/Cargo.toml" -p crux --bin crux
fi

exec uv run --quiet --with aiohttp --with websockets python3 - "$CRUX_BIN" "$KEEP" <<'PY'
import asyncio
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import urllib.request

from aiohttp import web


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


async def http_raw(host: str, port: int, request_bytes: bytes) -> str:
    reader, writer = await asyncio.open_connection(host, port)
    try:
        writer.write(request_bytes)
        await writer.drain()
        data = await asyncio.wait_for(reader.read(4096), timeout=5)
        return data.decode("utf-8", errors="replace")
    finally:
        writer.close()
        await writer.wait_closed()


async def main() -> None:
    crux_bin = sys.argv[1]
    keep = sys.argv[2] == "1"
    token = "e2e-owner-token"
    ctrl_port = free_port()

    rex_dir = tempfile.mkdtemp(prefix="crucible-rex-e2e-")
    rex_sock = os.path.join(rex_dir, "rex.sock")
    rex_endpoint = f"unix://{rex_sock}"
    tmp_state = None if keep else tempfile.mkdtemp(prefix="crucible-state-e2e-")
    state_dir = (
        os.path.expanduser("~/.local/state/crucible") if keep else tmp_state
    )

    print(f"[1/6] Starting isolated Rex server at {rex_endpoint}")
    subprocess.run(["rex", "-S", rex_endpoint, "server", "start"], check=True)
    try:
        subprocess.run(
            ["rex", "-S", rex_endpoint, "session", "new", "crucible-demo"],
            check=True,
            stdout=subprocess.DEVNULL,
        )

        state = {"running": True}

        async def handle_runs(request: web.Request) -> web.Response:
            if request.headers.get("Authorization") != f"Bearer {token}":
                return web.json_response({"error": "unauthorized"}, status=401)
            if state["running"]:
                return web.json_response(
                    [
                        {
                            "run_id": "run-e2e-1",
                            "name": "e2e-playbook",
                            "status": "running",
                        }
                    ]
                )
            return web.json_response([])

        async def handle_rex_ws(request: web.Request) -> web.StreamResponse:
            if request.headers.get("Authorization") != f"Bearer {token}":
                return web.json_response({"error": "forbidden"}, status=403)
            origin = request.headers.get("Origin")
            if origin is not None and origin != f"http://127.0.0.1:{ctrl_port}":
                return web.json_response({"error": "cross-origin rejected"}, status=403)

            ws = web.WebSocketResponse()
            await ws.prepare(request)
            reader, writer = await asyncio.open_unix_connection(rex_sock)

            async def tcp_to_ws() -> None:
                try:
                    while True:
                        chunk = await reader.read(16384)
                        if not chunk:
                            await ws.close()
                            break
                        await ws.send_bytes(chunk)
                except Exception:
                    pass

            async def ws_to_tcp() -> None:
                try:
                    async for msg in ws:
                        if msg.type == web.WSMsgType.BINARY:
                            writer.write(msg.data)
                            await writer.drain()
                        elif msg.type in (web.WSMsgType.CLOSE, web.WSMsgType.ERROR):
                            break
                finally:
                    writer.close()

            t1 = asyncio.create_task(tcp_to_ws())
            t2 = asyncio.create_task(ws_to_tcp())
            _, pending = await asyncio.wait(
                [t1, t2], return_when=asyncio.FIRST_COMPLETED
            )
            for p in pending:
                p.cancel()
            return ws

        app = web.Application()
        app.router.add_get("/api/runs", handle_runs)
        app.router.add_get("/api/runs/{run_id}/rex", handle_rex_ws)
        runner = web.AppRunner(app)
        await runner.setup()
        site = web.TCPSite(runner, "127.0.0.1", ctrl_port)
        await site.start()
        print(f"[2/6] Controller stub listening on http://127.0.0.1:{ctrl_port}")

        if not keep:
            os.makedirs(state_dir, exist_ok=True)
            with open(os.path.join(state_dir, "hosts.json"), "w") as f:
                json.dump(
                    {
                        "manual-sandbox": {
                            "label": "manual-sandbox",
                            "endpoint": "http://127.0.0.1:17301",
                        }
                    },
                    f,
                )

        watch_argv = [
            crux_bin,
            "--url",
            f"http://127.0.0.1:{ctrl_port}",
            "--api-token",
            token,
            "rex-watch",
            "--state-dir",
            state_dir,
            "--interval",
            "1",
            "--json",
        ]
        if not keep:
            watch_argv.append("--no-reload")

        proc = await asyncio.create_subprocess_exec(
            *watch_argv,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        try:
            line = await asyncio.wait_for(proc.stdout.readline(), timeout=10)
            ev = json.loads(line.decode())
            assert ev["event"] == "added", f"unexpected event: {ev}"
            assert ev["run_id"] == "run-e2e-1", f"unexpected run_id: {ev}"
            tunnel_endpoint = ev["endpoint"]
            tunnel_host_port = tunnel_endpoint.removeprefix("http://")
            tunnel_host, tunnel_port_s = tunnel_host_port.split(":")
            tunnel_port = int(tunnel_port_s)
            print(f"[3/6] rex-watch registered {ev['label']} -> {tunnel_endpoint}")

            hosts_lua = open(os.path.join(state_dir, "hosts.lua")).read()
            assert tunnel_endpoint in hosts_lua, f"missing tunnel in hosts.lua:\n{hosts_lua}"
            if not keep:
                assert "manual-sandbox" in hosts_lua, "manual host was clobbered"

            print(f"[4/6] Querying remote Rex session through tunnel...")
            rex_proc = await asyncio.create_subprocess_exec(
                "rex",
                "-S",
                tunnel_endpoint,
                "session",
                "list",
                "--json",
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            out_b, err_b = await asyncio.wait_for(rex_proc.communicate(), timeout=10)
            assert rex_proc.returncode == 0, f"rex session list failed: {err_b.decode()}"
            sessions = json.loads(out_b.decode())
            names = [s.get("label") or s.get("name") for s in sessions.get("sessions", [])]
            assert "crucible-demo" in names, f"expected crucible-demo in {sessions}"
            print(f"      Verified live session over tunnel: {names}")

            print("[5/6] Verifying security guards (local Origin/Host + controller CSWSH + /api/rex 404)...")
            bad_origin_resp = await http_raw(
                tunnel_host,
                tunnel_port,
                (
                    f"GET /api/control HTTP/1.1\r\n"
                    f"Host: {tunnel_host_port}\r\n"
                    f"Origin: https://evil.example\r\n\r\n"
                ).encode(),
            )
            assert bad_origin_resp.startswith("HTTP/1.1 403"), bad_origin_resp

            bad_host_resp = await http_raw(
                tunnel_host,
                tunnel_port,
                b"GET /api/control HTTP/1.1\r\nHost: rebind.evil.example\r\n\r\n",
            )
            assert bad_host_resp.startswith("HTTP/1.1 403"), bad_host_resp

            removed_rex_resp = await http_raw(
                "127.0.0.1",
                ctrl_port,
                f"GET /api/rex HTTP/1.1\r\nHost: 127.0.0.1:{ctrl_port}\r\n\r\n".encode(),
            )
            assert removed_rex_resp.startswith("HTTP/1.1 404"), removed_rex_resp

            if keep:
                print(
                    f"\nLive mode active (--keep):\n"
                    f"  Rex host label : e2e-playbook\n"
                    f"  Tunnel endpoint: {tunnel_endpoint}\n"
                    f"  Try            : rex -S {tunnel_endpoint} session list\n"
                    f"Press Ctrl+C to stop and clean up."
                )
                stop = asyncio.Event()
                loop = asyncio.get_running_loop()
                for sig in (signal.SIGINT, signal.SIGTERM):
                    loop.add_signal_handler(sig, stop.set)
                await stop.wait()
            else:
                print("[6/6] Ending run and verifying dynamic teardown...")
                state["running"] = False
                line2 = await asyncio.wait_for(proc.stdout.readline(), timeout=10)
                ev2 = json.loads(line2.decode())
                assert ev2["event"] == "removed", f"unexpected event: {ev2}"
                assert ev2["run_id"] == "run-e2e-1"

                hosts_lua_after = open(os.path.join(state_dir, "hosts.lua")).read()
                assert "e2e-playbook" not in hosts_lua_after, hosts_lua_after
                assert "manual-sandbox" in hosts_lua_after, hosts_lua_after
                print("ALL E2E CHECKS PASSED.")
        finally:
            proc.send_signal(signal.SIGINT)
            try:
                await asyncio.wait_for(proc.wait(), timeout=5)
            except asyncio.TimeoutError:
                proc.kill()
        await runner.cleanup()
    finally:
        subprocess.run(["rex", "-S", rex_endpoint, "server", "stop"], check=False)
        shutil.rmtree(rex_dir, ignore_errors=True)
        if tmp_state is not None:
            shutil.rmtree(tmp_state, ignore_errors=True)


if __name__ == "__main__":
    asyncio.run(main())
PY
