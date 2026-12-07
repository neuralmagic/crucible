#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KEEP=0
HUB_ONLY=0
HUB_ADDR="${HUB_ADDR:-127.0.0.1:17297}"
for arg in "$@"; do
  case "$arg" in
    --keep) KEEP=1 ;;
    --hub) HUB_ONLY=1 ;;
    -h|--help)
      cat <<'EOF'
Usage: scripts/rex-watch-e2e.sh [--hub] [--keep]

End-to-end local test for client-side dynamic Rex fan-in (`crux rex-watch`):
  1. Per-run tunnel mode (`crux rex-watch`):
     - Starts an isolated Rex server simulating a live runner pod.
     - Starts a controller stub enforcing Bearer auth + CSWSH Origin checks on
       /api/runs/{run_id}/rex and /api/runs/{run_id}/attach (and 404 on /api/rex).
     - Verifies hosts.json/hosts.lua generation, live `rex session list` over
       the WebSocket tunnel, local Origin/Host guards, and dynamic teardown.
  2. Zero-click hub mode (`crux rex-watch --hub 127.0.0.1:<port>`):
     - Starts a single local Rex hub, verifies a live session appears
       automatically when a run starts and disappears when the run finishes.

Options:
  --hub    In --keep mode, run the zero-click local Rex hub on $HUB_ADDR
           (default 127.0.0.1:17297) instead of per-run hosts.lua mode.
  --keep   Keep running until Ctrl+C so you can attach live in Rex.app.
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

exec uv run --quiet --with aiohttp --with websockets python3 - "$CRUX_BIN" "$KEEP" "$HUB_ONLY" "$HUB_ADDR" <<'PY'
import asyncio
import fcntl
import json
import os
import pty
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios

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
    hub_only = sys.argv[3] == "1"
    hub_addr_keep = sys.argv[4]
    token = "e2e-owner-token"
    ctrl_port = free_port()

    rex_dir = tempfile.mkdtemp(prefix="crucible-rex-e2e-")
    rex_sock = os.path.join(rex_dir, "rex.sock")
    rex_endpoint = f"unix://{rex_sock}"
    tmp_state = None if (keep and not hub_only) else tempfile.mkdtemp(prefix="crucible-state-e2e-")
    state_dir = (
        os.path.expanduser("~/.local/state/crucible") if (keep and not hub_only) else tmp_state
    )

    print(f"[1/7] Starting isolated Rex server at {rex_endpoint}")
    subprocess.run(
        [
            "rex",
            "-S",
            rex_endpoint,
            "server",
            "start",
            "--state-dir",
            os.path.join(rex_dir, "state"),
            "--restore=false",
        ],
        check=True,
    )
    try:
        subprocess.run(
            ["rex", "-S", rex_endpoint, "session", "new", "crucible-demo"],
            check=True,
            stdout=subprocess.DEVNULL,
        )

        state = {
            "runs": [
                {"run_id": "run-e2e-1", "name": "e2e-playbook", "status": "running"}
            ]
        }

        import time
        started_at = time.monotonic()

        async def handle_runs(request: web.Request) -> web.Response:
            if request.headers.get("Authorization") != f"Bearer {token}":
                return web.json_response({"error": "unauthorized"}, status=401)
            return web.json_response(state["runs"])

        async def handle_run_detail(request: web.Request) -> web.Response:
            if request.headers.get("Authorization") != f"Bearer {token}":
                return web.json_response({"error": "unauthorized"}, status=401)
            run_id = request.match_info["run_id"]
            for r in state["runs"]:
                if r["run_id"] == run_id:
                    return web.json_response(r)
            return web.json_response({"run_id": run_id, "status": "completed"})

        async def handle_run_graph(request: web.Request) -> web.Response:
            if request.headers.get("Authorization") != f"Bearer {token}":
                return web.json_response({"error": "unauthorized"}, status=401)
            run_id = request.match_info["run_id"]
            elapsed = int(time.monotonic() - started_at)
            step = (elapsed // 4) % 4
            results = [
                {"iter": 1, "task": "checkout", "status": "passed", "secs": 1.2, "note": "repo synced"},
                {
                    "iter": 1,
                    "task": "agent",
                    "status": "running" if step < 2 else "passed",
                    "secs": float(max(1, elapsed)),
                    "cost_usd": 0.14,
                    "note": f"editing workspace ({run_id})",
                },
            ]
            if step >= 2:
                results.append(
                    {
                        "iter": 1,
                        "task": "verify",
                        "status": "running" if step == 2 else "passed",
                        "secs": 3.4,
                        "note": "cargo test + clippy",
                    }
                )
            return web.json_response(
                {
                    "plan_version": 1,
                    "tasks": [
                        {"name": "checkout", "kind": "command", "depends_on": [], "needs": "all", "required": True},
                        {"name": "agent", "kind": "agent", "depends_on": ["checkout"], "needs": "all", "required": True},
                        {"name": "verify", "kind": "gate", "depends_on": ["agent"], "needs": "all", "required": True},
                        {"name": "publish", "kind": "command", "depends_on": ["verify"], "needs": "all", "required": True},
                    ],
                    "results": results,
                }
            )

        async def handle_run_log(request: web.Request) -> web.Response:
            if request.headers.get("Authorization") != f"Bearer {token}":
                return web.json_response({"error": "unauthorized"}, status=401)
            run_id = request.match_info["run_id"]
            cursor = int(request.query.get("cursor", "0"))
            elapsed = max(1, int(time.monotonic() - started_at))
            lines = [
                f"[crucible] run={run_id} dispatch=pod sandbox=openshell\n",
                f"[crucible] task=checkout status=passed (1.2s)\n",
                f"[crucible] task=agent status=running model=claude-sonnet\n",
            ]
            for tick in range(1, min(elapsed // 2 + 2, 40)):
                lines.append(f"[crucible] {run_id} turn={tick} tool=edit_file ok\n")
            full = "".join(lines).encode("utf-8")
            chunk = full[cursor:]
            return web.json_response(
                {
                    "dispatch": "pod",
                    "text": chunk.decode("utf-8", errors="replace"),
                    "truncated": False,
                    "start": cursor,
                    "next": len(full),
                    "total_bytes": len(full),
                    "source": "live",
                }
            )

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
            _, pending = await asyncio.wait([t1, t2], return_when=asyncio.FIRST_COMPLETED)
            for p in pending:
                p.cancel()
            return ws

        active_ws: set[web.WebSocketResponse] = set()

        async def handle_attach_ws(request: web.Request) -> web.StreamResponse:
            if request.headers.get("Authorization") != f"Bearer {token}":
                return web.json_response({"error": "forbidden"}, status=403)
            run_id = request.match_info["run_id"]
            ws = web.WebSocketResponse()
            await ws.prepare(request)
            active_ws.add(ws)

            master_fd, slave_fd = pty.openpty()
            cmd_script = (
                f"echo '=== Crucible live workflow {run_id} ==='; "
                f"i=1; while [ $i -le 60 ]; do "
                f"  printf '[%s] %s step %d/60\\n' \"$(date +%H:%M:%S)\" \"{run_id}\" \"$i\"; "
                f"  i=$((i+1)); sleep 2; "
                f"done; exec /bin/sh"
            )
            proc = await asyncio.create_subprocess_exec(
                "/bin/sh",
                "-c",
                cmd_script,
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                preexec_fn=os.setsid,
            )
            os.close(slave_fd)
            loop = asyncio.get_running_loop()

            async def pty_to_ws() -> None:
                try:
                    while not ws.closed:
                        data = await loop.run_in_executor(None, os.read, master_fd, 4096)
                        if not data:
                            break
                        await ws.send_bytes(data)
                except (OSError, ConnectionResetError, RuntimeError):
                    pass

            async def ws_to_pty() -> None:
                async for msg in ws:
                    if msg.type == web.WSMsgType.BINARY:
                        try:
                            os.write(master_fd, msg.data)
                        except OSError:
                            break
                    elif msg.type == web.WSMsgType.TEXT:
                        try:
                            ctrl = json.loads(msg.data)
                            if ctrl.get("type") == "resize":
                                winsz = struct.pack("HHHH", int(ctrl["rows"]), int(ctrl["cols"]), 0, 0)
                                fcntl.ioctl(master_fd, termios.TIOCSWINSZ, winsz)
                        except Exception:
                            pass
                    elif msg.type in (web.WSMsgType.CLOSE, web.WSMsgType.ERROR):
                        break

            t1 = asyncio.create_task(pty_to_ws())
            t2 = asyncio.create_task(ws_to_pty())
            _, pending = await asyncio.wait([t1, t2], return_when=asyncio.FIRST_COMPLETED)
            for p in pending:
                p.cancel()
            active_ws.discard(ws)
            try:
                proc.terminate()
            except ProcessLookupError:
                pass
            try:
                os.close(master_fd)
            except OSError:
                pass
            return ws

        async def on_shutdown(_app: web.Application) -> None:
            for ws in list(active_ws):
                await ws.close()

        app = web.Application()
        app.on_shutdown.append(on_shutdown)
        app.router.add_get("/api/runs", handle_runs)
        app.router.add_get("/api/runs/{run_id}", handle_run_detail)
        app.router.add_get("/api/runs/{run_id}/graph", handle_run_graph)
        app.router.add_get("/api/runs/{run_id}/log", handle_run_log)
        app.router.add_get("/api/runs/{run_id}/rex", handle_rex_ws)
        app.router.add_get("/api/runs/{run_id}/attach", handle_attach_ws)
        runner = web.AppRunner(app)
        await runner.setup()
        site = web.TCPSite(runner, "127.0.0.1", ctrl_port)
        await site.start()
        print(f"[2/7] Controller stub listening on http://127.0.0.1:{ctrl_port}")

        if keep and hub_only:
            state["runs"] = [
                {"run_id": "run-counter-1", "name": "counter-workflow", "status": "running"},
                {"run_id": "run-triage-2", "name": "triage-workflow", "status": "running"},
                {"run_id": "run-eval-3", "name": "eval-sweep", "status": "running"},
            ]
            hub_proc = await asyncio.create_subprocess_exec(
                crux_bin,
                "--url",
                f"http://127.0.0.1:{ctrl_port}",
                "--api-token",
                token,
                "rex-watch",
                "--hub",
                hub_addr_keep,
                "--state-dir",
                state_dir,
                "--interval",
                "1",
                "--json",
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            try:
                added = []
                for _ in range(len(state["runs"])):
                    line = await asyncio.wait_for(hub_proc.stdout.readline(), timeout=15)
                    added.append(json.loads(line.decode()))
                labels = ", ".join(ev["label"] for ev in added)
                print(
                    f"\nLive zero-click Rex hub active (--hub --keep):\n"
                    f"  Hub endpoint    : http://{hub_addr_keep}\n"
                    f"  Dynamic sessions: {labels}\n"
                    f"  Try             : rex -S http://{hub_addr_keep} ls\n"
                    f"Press Ctrl+C to stop and clean up."
                )
                stop = asyncio.Event()
                loop = asyncio.get_running_loop()
                for sig in (signal.SIGINT, signal.SIGTERM):
                    loop.add_signal_handler(sig, stop.set)
                await stop.wait()
            finally:
                hub_proc.send_signal(signal.SIGINT)
                try:
                    await asyncio.wait_for(hub_proc.wait(), timeout=5)
                except asyncio.TimeoutError:
                    hub_proc.kill()
            await runner.cleanup()
            return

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
            print(f"[3/7] rex-watch registered {ev['label']} -> {tunnel_endpoint}")

            hosts_lua = open(os.path.join(state_dir, "hosts.lua")).read()
            assert tunnel_endpoint in hosts_lua, f"missing tunnel in hosts.lua:\n{hosts_lua}"
            if not keep:
                assert "manual-sandbox" in hosts_lua, "manual host was clobbered"

            print("[4/7] Querying remote Rex session through tunnel...")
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

            print("[5/7] Verifying security guards (local Origin/Host + controller CSWSH + /api/rex 404)...")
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
                print("[6/7] Ending run and verifying dynamic teardown...")
                state["runs"] = []
                line2 = await asyncio.wait_for(proc.stdout.readline(), timeout=10)
                ev2 = json.loads(line2.decode())
                assert ev2["event"] == "removed", f"unexpected event: {ev2}"
                assert ev2["run_id"] == "run-e2e-1"

                hosts_lua_after = open(os.path.join(state_dir, "hosts.lua")).read()
                assert "e2e-playbook" not in hosts_lua_after, hosts_lua_after
                assert "manual-sandbox" in hosts_lua_after, hosts_lua_after
        finally:
            proc.send_signal(signal.SIGINT)
            try:
                await asyncio.wait_for(proc.wait(), timeout=5)
            except asyncio.TimeoutError:
                proc.kill()

        if not keep:
            print("[7/7] Verifying zero-click local Rex hub mode (`crux rex-watch --hub`)...")
            state["runs"] = [
                {"run_id": "run-e2e-1", "name": "e2e-playbook", "status": "running"}
            ]
            hub_port = free_port()
            hub_http = f"http://127.0.0.1:{hub_port}"
            hub_proc = await asyncio.create_subprocess_exec(
                crux_bin,
                "--url",
                f"http://127.0.0.1:{ctrl_port}",
                "--api-token",
                token,
                "rex-watch",
                "--hub",
                f"127.0.0.1:{hub_port}",
                "--state-dir",
                state_dir,
                "--interval",
                "1",
                "--json",
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            try:
                line = await asyncio.wait_for(hub_proc.stdout.readline(), timeout=15)
                ev = json.loads(line.decode())
                assert ev["event"] == "added", f"unexpected hub event: {ev}"
                assert ev["run_id"] == "run-e2e-1"

                ls_proc = await asyncio.create_subprocess_exec(
                    "rex",
                    "-S",
                    hub_http,
                    "session",
                    "list",
                    "--json",
                    stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.PIPE,
                )
                out_b, err_b = await asyncio.wait_for(ls_proc.communicate(), timeout=10)
                assert ls_proc.returncode == 0, f"hub session list failed: {err_b.decode()}"
                hub_sessions = json.loads(out_b.decode())
                hub_names = [s.get("label") or s.get("name") for s in hub_sessions.get("sessions", [])]
                assert "e2e-playbook" in hub_names, f"expected e2e-playbook in {hub_sessions}"
                print(f"      Verified live zero-click hub session: {hub_names}")

                state["runs"] = []
                line2 = await asyncio.wait_for(hub_proc.stdout.readline(), timeout=15)
                ev2 = json.loads(line2.decode())
                assert ev2["event"] == "removed", f"unexpected hub remove event: {ev2}"

                ls_proc2 = await asyncio.create_subprocess_exec(
                    "rex",
                    "-S",
                    hub_http,
                    "session",
                    "list",
                    "--json",
                    stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.PIPE,
                )
                out_b2, _ = await asyncio.wait_for(ls_proc2.communicate(), timeout=10)
                hub_sessions2 = json.loads(out_b2.decode())
                assert hub_sessions2.get("sessions", []) == [], f"stale hub sessions: {hub_sessions2}"
                print("ALL E2E CHECKS PASSED.")
            finally:
                hub_proc.send_signal(signal.SIGINT)
                try:
                    await asyncio.wait_for(hub_proc.wait(), timeout=5)
                except asyncio.TimeoutError:
                    hub_proc.kill()

        await runner.cleanup()
    finally:
        subprocess.run(["rex", "-S", rex_endpoint, "server", "stop"], check=False)
        shutil.rmtree(rex_dir, ignore_errors=True)
        if tmp_state is not None:
            shutil.rmtree(tmp_state, ignore_errors=True)


if __name__ == "__main__":
    asyncio.run(main())
PY
