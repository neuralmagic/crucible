"""Submit an exposed Kueue Deployment with SPIRE mTLS tunneling enabled, verify plaintext
access is refused, and fetch the nonce through the loop-pod HTTP CONNECT tunnel proxy."""

import asyncio
import http.client
import json
import os
import urllib.parse
import urllib.request

from crucible_kueue import AsyncClient

SERVER = {
    "apiVersion": "apps/v1",
    "kind": "Deployment",
    "metadata": {"name": "task-tunnel-serve"},
    "spec": {
        "replicas": 1,
        "template": {
            "spec": {
                "containers": [
                    {
                        "name": "server",
                        "image": "@IMAGE@",
                        "command": [
                            "sh",
                            "-c",
                            "mkdir -p /tmp/www && printf '%s' '@NONCE@' > /tmp/www/nonce"
                            " && cd /tmp/www && exec python3 -m http.server 8000",
                        ],
                        "ports": [{"containerPort": 8000}],
                        "readinessProbe": {
                            "httpGet": {"path": "/nonce", "port": 8000},
                            "initialDelaySeconds": 1,
                            "periodSeconds": 2,
                        },
                        "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}},
                    }
                ]
            }
        },
    },
}


def fetch_via_tunnel(proxy_url: str, target_host: str, target_port: int, path: str) -> str:
    parsed = urllib.parse.urlparse(proxy_url)
    conn = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=15)
    try:
        conn.set_tunnel(target_host, target_port)
        conn.request("GET", path)
        resp = conn.getresponse()
        body = resp.read().decode("utf-8")
        if resp.status != 200:
            raise RuntimeError(f"unexpected HTTP {resp.status}: {body}")
        return body
    finally:
        conn.close()


def plaintext_blocked(target_host: str, target_port: int) -> bool:
    try:
        urllib.request.urlopen(f"http://{target_host}:{target_port}/nonce", timeout=5)
        return False
    except Exception:
        return True


async def main() -> None:
    proxy_url = os.environ.get("CRUCIBLE_KUEUE_TUNNEL_PROXY")
    if not proxy_url:
        raise RuntimeError("CRUCIBLE_KUEUE_TUNNEL_PROXY is not set")

    kueue = AsyncClient()
    submitted = await kueue.submit("@QUEUE@", SERVER, expose=[8000])
    service = submitted["service"]
    host = service["host"]
    tunnel_port = service.get("tunnel_port")
    await kueue.wait("Deployment", "task-tunnel-serve", "ready", timeout=240)

    blocked = await asyncio.to_thread(plaintext_blocked, host, 8000)
    last_err = None
    body = None
    async with kueue.tunnel(host, 8000) as local_url:
        for _ in range(10):
            try:
                body = await asyncio.to_thread(
                    lambda: urllib.request.urlopen(f"{local_url}/nonce", timeout=15)
                    .read()
                    .decode("utf-8")
                )
                break
            except Exception as err:
                last_err = str(err)
                await asyncio.sleep(2)
    if body is None:
        raise RuntimeError(f"tunnel request failed: {last_err}")

    sdk_server = json.loads(json.dumps(SERVER))
    sdk_server["metadata"]["name"] = "task-tunnel-sdk"
    serving_body = None
    async with kueue.serving("@QUEUE@", sdk_server, 8000, timeout=240) as url:
        for _ in range(10):
            try:
                serving_body = await asyncio.to_thread(
                    lambda: urllib.request.urlopen(f"{url}/nonce", timeout=15)
                    .read()
                    .decode("utf-8")
                )
                break
            except Exception as err:
                last_err = str(err)
                await asyncio.sleep(2)
    if serving_body is None:
        raise RuntimeError(f"serving() tunnel request failed: {last_err}")

    print(
        json.dumps(
            {
                "proxy_url": proxy_url,
                "host": host,
                "tunnel_port": tunnel_port,
                "plaintext_blocked": blocked,
                "nonce_matched": body == "@NONCE@",
                "serving_matched": serving_body == "@NONCE@",
            }
        )
    )


asyncio.run(main())
