"""The Python client against a real crucible-kueue router on loopback.

The server is `cargo run -p crucible-kueue-client --example serve`: the shipped
router and tool policy, a signer for task tokens, and a kube client whose API
server never answers. A call the server refuses fails with its refusal; one it
lets through fails only when it reaches Kubernetes.
"""

from __future__ import annotations

import asyncio
import contextlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import subprocess
import threading
import time
from pathlib import Path
from typing import Any, Callable, Iterator

import pytest

from crucible_kueue import AsyncClient, Client, KueueError, ToolError

REPO = Path(__file__).resolve().parents[2]


class Served:
    def __init__(self, url: str, token: str) -> None:
        self.url = url
        self.token = token


@pytest.fixture(scope="session")
def served() -> Iterator[Served]:
    process = subprocess.Popen(
        [
            "cargo",
            "run",
            "-q",
            "-p",
            "crucible-kueue-client",
            "--features",
            "environments",
            "--example",
            "serve",
        ],
        cwd=REPO,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
        env={**os.environ, "SQLX_OFFLINE": "true"},
    )
    assert process.stdout is not None and process.stdin is not None
    line = process.stdout.readline()
    assert line, "the test server printed nothing"
    ready = json.loads(line)
    yield Served(ready["url"], ready["token"])
    process.stdin.close()
    process.wait(timeout=30)


def task_env(served: Served, token_file: Path) -> str:
    return json.dumps(
        [{"name": "kueue", "url": served.url, "token_file": str(token_file)}]
    )


def test_a_task_reaches_the_server_it_was_granted_as_the_run(
    served: Served, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    token_file = tmp_path / "kueue"
    token_file.write_text(served.token)
    monkeypatch.setenv("CRUCIBLE_TASK_SERVERS", task_env(served, token_file))

    who = Client().whoami()

    assert who["status"] == "ok"
    assert who["kube_user"] == "crucible:run:crucible-run-brave-otter"
    assert who["launched_by"] == "alice"
    assert who["namespaces"] == ["team-e2e"]


def test_each_call_reads_the_token_file_again(
    served: Served, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    token_file = tmp_path / "kueue"
    token_file.write_text("not-a-token")
    monkeypatch.setenv("CRUCIBLE_TASK_SERVERS", task_env(served, token_file))
    client = Client()

    with pytest.raises(KueueError) as refused:
        client.whoami()
    assert refused.value.kind == "refused"
    assert refused.value.detail["http_status"] == 401

    token_file.write_text(served.token + "\n")
    assert client.whoami()["status"] == "ok"

    token_file.unlink()
    with pytest.raises(KueueError) as gone:
        client.whoami()
    assert gone.value.kind == "token"


def test_a_refusal_is_a_tool_error_that_says_whether_to_retry(served: Served) -> None:
    client = Client(url=served.url, token=served.token)

    with pytest.raises(ToolError) as elsewhere:
        client.queue_describe("gpu", namespace="team-b")
    assert (elsewhere.value.status, elsewhere.value.retryable) == ("refused", False)
    assert "access check queue-get" in elsewhere.value.body["error"]

    with pytest.raises(ToolError) as unreachable:
        client.queue_describe("gpu")
    assert (unreachable.value.status, unreachable.value.retryable) == ("error", True)

    with pytest.raises(ToolError) as waited:
        client.wait("Job", "train", timeout=1)
    assert (waited.value.status, waited.value.retryable) == ("error", True)


def test_arguments_left_unset_are_not_sent(served: Served) -> None:
    client = Client(url=served.url, token=served.token)
    assert client.call("whoami", namespace=None)["namespace"] == "team-e2e"
    with pytest.raises(ToolError) as default:
        client.call("queue_describe", queue="gpu", namespace=None)
    assert default.value.status == "error", "the token's namespace, which the run may read"
    with pytest.raises(ToolError) as named:
        client.call("queue_describe", queue="gpu", namespace="team-b")
    assert named.value.status == "refused"


def test_a_task_without_the_grant_is_told_what_to_declare(
    served: Served, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv("CRUCIBLE_TASK_SERVERS", raising=False)
    with pytest.raises(KueueError) as unset:
        Client()
    assert unset.value.kind == "not_granted"
    assert "[workflow] servers" in str(unset.value)

    monkeypatch.setenv(
        "CRUCIBLE_TASK_SERVERS", task_env(served, tmp_path / "kueue")
    )
    with pytest.raises(KueueError) as other:
        Client("buildit")
    assert other.value.kind == "not_granted"
    assert '["kueue"]' in str(other.value)


def test_a_token_needs_a_url_and_only_one_source(served: Served) -> None:
    with pytest.raises(ValueError):
        Client(token="t")
    with pytest.raises(ValueError):
        Client(url=served.url)
    with pytest.raises(ValueError):
        Client(url=served.url, token="t", token_file="/f")


def test_a_server_that_is_not_there_is_a_transport_error() -> None:
    client = Client(url="http://127.0.0.1:1/mcp", token="t")
    with pytest.raises(KueueError) as unreachable:
        client.whoami()
    assert unreachable.value.kind == "transport"


def test_an_async_task_awaits_its_calls_together(
    served: Served, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    token_file = tmp_path / "kueue"
    token_file.write_text(served.token)
    monkeypatch.setenv("CRUCIBLE_TASK_SERVERS", task_env(served, token_file))

    async def task() -> tuple[dict, BaseException, BaseException, BaseException]:
        kueue = AsyncClient()
        return await asyncio.gather(
            kueue.whoami(),
            kueue.queue_describe("gpu", namespace="team-b"),
            kueue.queue_describe("gpu"),
            kueue.wait("Job", "train", timeout=1),
            return_exceptions=True,
        )

    who, elsewhere, unreachable, waited = asyncio.run(task())

    assert who["kube_user"] == "crucible:run:crucible-run-brave-otter"
    assert isinstance(elsewhere, ToolError)
    assert (elsewhere.status, elsewhere.retryable) == ("refused", False)
    assert isinstance(unreachable, ToolError)
    assert (unreachable.status, unreachable.retryable) == ("error", True)
    assert isinstance(waited, ToolError)
    assert (waited.status, waited.retryable) == ("error", True)


def test_an_async_call_reads_the_token_file_each_time(
    served: Served, tmp_path: Path
) -> None:
    token_file = tmp_path / "kueue"
    token_file.write_text("not-a-token")

    async def task() -> tuple[int, str]:
        kueue = AsyncClient(url=served.url, token_file=str(token_file))
        with pytest.raises(KueueError) as refused:
            await kueue.whoami()
        token_file.write_text(served.token)
        return refused.value.detail["http_status"], (await kueue.whoami())["status"]

    assert asyncio.run(task()) == (401, "ok")


def test_a_cancelled_wait_stops_waiting(served: Served) -> None:
    async def task() -> bool:
        kueue = AsyncClient(url="http://10.255.255.1:9/mcp", token=served.token)
        waiting = asyncio.ensure_future(kueue.wait("Job", "train", timeout=600))
        await asyncio.sleep(0.2)
        waiting.cancel()
        try:
            await waiting
        except asyncio.CancelledError:
            return True
        return False

    assert asyncio.run(task())


def test_exposing_ports_is_part_of_the_plan(
    served: Served,
) -> None:
    client = Client(url=served.url, token=served.token)
    job = {
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": "train"},
        "spec": {"template": {"spec": {"restartPolicy": "Never", "containers": [
            {"name": "c", "image": "ubi9"}
        ]}}},
    }
    with pytest.raises(ToolError) as batch:
        client.workload_plan("gpu", job, expose=[8000])
    assert batch.value.status == "error", "the queue is read before the manifest"


def test_results_from_a_server_that_collects_none_are_refused(
    served: Served, tmp_path: Path
) -> None:
    dest = tmp_path / "out"
    client = Client(url=served.url, token=served.token)

    with pytest.raises(ToolError) as refused:
        client.results("Job", "bench", dest)
    assert refused.value.status == "refused"
    assert refused.value.body["error"].startswith("this server collects no results")

    with pytest.raises(ToolError) as listed:
        client.workload_results("Job", "bench", all=True, namespace="team-b")
    assert "access check pod-logs" in listed.value.body["error"]

    async def task() -> ToolError:
        with pytest.raises(ToolError) as refused:
            await AsyncClient(url=served.url, token=served.token).results(
                "Job", "bench", dest, pod="bench-abcde"
            )
        return refused.value

    assert asyncio.run(task()).status == "refused"
    assert not dest.exists()


def test_environment_arguments_reach_the_server(served: Served) -> None:
    client = Client(url=served.url, token=served.token)
    with pytest.raises(ToolError) as short:
        client.environment_create("kserve", "gpu", duration_seconds=60)
    assert short.value.status == "refused"
    policy = {
        "apiVersion": "admissionregistration.k8s.io/v1",
        "kind": "MutatingAdmissionPolicy",
        "metadata": {"name": "crucible-kueue-host-ids"},
    }
    with pytest.raises(ToolError) as reserved:
        client.environment_apply("kserve", [policy])
    assert reserved.value.status == "refused"
    assert "crucible-kueue-host-ids" in reserved.value.body["error"]


@contextlib.contextmanager
def mcp_stub(respond: Callable[[str, dict[str, Any]], dict[str, Any]]) -> Iterator[str]:
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            req = json.loads(self.rfile.read(length))
            params = req["params"]
            reply = respond(params["name"], params["arguments"])
            body = json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {"content": [{"type": "text", "text": json.dumps(reply)}]},
                }
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        host, port = server.server_address
        yield f"http://{host}:{port}/mcp"
    finally:
        server.shutdown()
        server.server_close()


def test_follow_logs_handles_carriage_returns_and_advances_to_max() -> None:
    def make_replies() -> list[dict[str, Any]]:
        return [
            {
                "status": "ok",
                "logs": [
                    {
                        "pod": "vllm-a",
                        "log": (
                            "2026-12-04T12:00:01.000000000Z starting\n"
                            "2026-12-04T12:00:02.000000000Z Fetching 9 files: 0%"
                            "\rLoading safetensors...\rFetching 9 files: 100%\n"
                            "2026-12-04T12:00:03.000000000Z ready\r\n"
                        ),
                    },
                    {
                        "pod": "vllm-b",
                        "log": "2026-12-04T12:00:05.000000000Z worker ready\n",
                    },
                ],
            },
            {
                "status": "ok",
                "logs": [
                    {
                        "pod": "vllm-b",
                        "log": (
                            "2026-12-04T12:00:05.000000000Z worker ready\n"
                            "2026-12-04T12:00:06.000000000Z serving\n"
                        ),
                    },
                ],
            },
            {"status": "not_found", "retryable": False, "error": "workload gone"},
        ]

    expected_lines = [
        ("vllm-a", "2026-12-04T12:00:01.000000000Z starting"),
        (
            "vllm-a",
            "2026-12-04T12:00:02.000000000Z Fetching 9 files: 0%"
            "\rLoading safetensors...\rFetching 9 files: 100%",
        ),
        ("vllm-a", "2026-12-04T12:00:03.000000000Z ready"),
        ("vllm-b", "2026-12-04T12:00:05.000000000Z worker ready"),
        ("vllm-b", "2026-12-04T12:00:06.000000000Z serving"),
    ]
    expected_since = [
        "1970-01-01T00:00:00Z",
        "2026-12-04T12:00:05.000000000Z",
        "2026-12-04T12:00:06.000000000Z",
    ]

    async_replies = make_replies()
    async_since: list[str] = []

    def respond_async(tool: str, args: dict[str, Any]) -> dict[str, Any]:
        assert tool == "workload_logs"
        async_since.append(args["since_time"])
        return async_replies.pop(0)

    with mcp_stub(respond_async) as url:
        async def collect() -> list[tuple[str, str]]:
            kueue = AsyncClient(url=url, token="t")
            return [item async for item in kueue.follow_logs("Deployment", "vllm")]

        assert asyncio.run(collect()) == expected_lines
        assert async_since == expected_since

    sync_replies = make_replies()
    sync_since: list[str] = []

    def respond_sync(tool: str, args: dict[str, Any]) -> dict[str, Any]:
        assert tool == "workload_logs"
        sync_since.append(args["since_time"])
        return sync_replies.pop(0)

    with mcp_stub(respond_sync) as url:
        client = Client(url=url, token="t")
        assert list(client.follow_logs("Deployment", "vllm")) == expected_lines
        assert sync_since == expected_since


def test_capture_logs_collects_into_a_list_or_writes_a_file(tmp_path: Path) -> None:
    def make_responder() -> Callable[[str, dict[str, Any]], dict[str, Any]]:
        replies: list[dict[str, Any]] = [
            {
                "status": "ok",
                "logs": [
                    {
                        "pod": "vllm-0",
                        "log": (
                            "2026-12-04T12:00:01.000000000Z line one\n"
                            "2026-12-04T12:00:02.000000000Z line two\n"
                        ),
                    }
                ],
            },
            {"status": "not_found", "retryable": False, "error": "gone"},
        ]

        def respond(tool: str, args: dict[str, Any]) -> dict[str, Any]:
            assert tool == "workload_logs"
            return replies.pop(0) if replies else {
                "status": "not_found",
                "retryable": False,
                "error": "gone",
            }

        return respond

    expected = [
        ("vllm-0", "2026-12-04T12:00:01.000000000Z line one"),
        ("vllm-0", "2026-12-04T12:00:02.000000000Z line two"),
    ]
    expected_text = (
        "vllm-0 2026-12-04T12:00:01.000000000Z line one\n"
        "vllm-0 2026-12-04T12:00:02.000000000Z line two\n"
    )

    with mcp_stub(make_responder()) as url:
        async def run_async_list() -> list[tuple[str, str]]:
            kueue = AsyncClient(url=url, token="t")
            async with kueue.capture_logs("Deployment", "vllm") as captured:
                while len(captured) < 2:
                    await asyncio.sleep(0.01)
            return captured

        assert asyncio.run(run_async_list()) == expected

    async_file = tmp_path / "async" / "vllm.log"
    with mcp_stub(make_responder()) as url:
        async def run_async_file() -> None:
            kueue = AsyncClient(url=url, token="t")
            async with kueue.capture_logs("Deployment", "vllm", async_file):
                while not async_file.exists() or len(async_file.read_text().splitlines()) < 2:
                    await asyncio.sleep(0.01)

        asyncio.run(run_async_file())
        assert async_file.read_text() == expected_text

    with mcp_stub(make_responder()) as url:
        client = Client(url=url, token="t")
        with client.capture_logs("Deployment", "vllm") as captured:
            deadline = time.monotonic() + 5.0
            while len(captured) < 2 and time.monotonic() < deadline:
                time.sleep(0.01)
        assert captured == expected

    sync_file = tmp_path / "sync" / "vllm.log"
    with mcp_stub(make_responder()) as url:
        client = Client(url=url, token="t")
        with client.capture_logs("Deployment", "vllm", sync_file):
            deadline = time.monotonic() + 5.0
            while (
                not sync_file.exists()
                or len(sync_file.read_text().splitlines()) < 2
            ) and time.monotonic() < deadline:
                time.sleep(0.01)
        assert sync_file.read_text() == expected_text


def test_serving_with_log_file_captures_logs_and_deletes_on_exit(tmp_path: Path) -> None:
    manifest = {
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "vllm"},
    }

    def make_responder() -> tuple[list[str], Callable[[str, dict[str, Any]], dict[str, Any]]]:
        calls: list[str] = []
        sent_logs = False

        def respond(tool: str, args: dict[str, Any]) -> dict[str, Any]:
            nonlocal sent_logs
            calls.append(tool)
            if tool == "workload_plan":
                return {"status": "ok", "plan_hash": "abc"}
            if tool == "workload_submit":
                return {
                    "status": "ok",
                    "name": "vllm-1",
                    "service": {"host": "vllm-1.team.svc.cluster.local", "ports": [8000]},
                }
            if tool == "workload_status":
                return {"status": "ok", "wait": {"ended": "reached"}}
            if tool == "workload_logs":
                if not sent_logs:
                    sent_logs = True
                    return {
                        "status": "ok",
                        "logs": [
                            {
                                "pod": "vllm-1-abc",
                                "log": "2026-12-04T12:00:01.000000000Z model loaded\n",
                            }
                        ],
                    }
                return {"status": "not_found", "retryable": False, "error": "gone"}
            if tool == "workload_delete":
                return {"status": "ok"}
            raise AssertionError(f"unexpected tool {tool}")

        return calls, respond

    async_log = tmp_path / "serving-async.log"
    calls, respond = make_responder()
    with mcp_stub(respond) as url:
        async def run_async() -> str:
            kueue = AsyncClient(url=url, token="t")
            async with kueue.serving("gpu", manifest, 8000, log_file=async_log) as endpoint:
                while not async_log.exists() or not async_log.read_text():
                    await asyncio.sleep(0.01)
                return endpoint

        assert asyncio.run(run_async()) == "http://vllm-1.team.svc.cluster.local:8000"
    assert async_log.read_text() == "vllm-1-abc 2026-12-04T12:00:01.000000000Z model loaded\n"
    assert "workload_delete" in calls

    sync_log = tmp_path / "serving-sync.log"
    calls, respond = make_responder()
    with mcp_stub(respond) as url:
        client = Client(url=url, token="t")
        with client.serving("gpu", manifest, 8000, log_file=sync_log) as endpoint:
            deadline = time.monotonic() + 5.0
            while (
                not sync_log.exists() or not sync_log.read_text()
            ) and time.monotonic() < deadline:
                time.sleep(0.01)
            assert endpoint == "http://vllm-1.team.svc.cluster.local:8000"
    assert sync_log.read_text() == "vllm-1-abc 2026-12-04T12:00:01.000000000Z model loaded\n"
    assert "workload_delete" in calls


def test_environment_kubeconfig_writes_proxy_config_and_cleans_up(
    served: Served, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    token_file = tmp_path / "kueue"
    token_file.write_text(served.token)
    monkeypatch.setenv("CRUCIBLE_TASK_SERVERS", task_env(served, token_file))
    monkeypatch.setenv("KUBECONFIG", "/original/kubeconfig")

    base = served.url.removesuffix("/mcp")
    client = Client()
    with client.environment_kubeconfig("dev") as path:
        assert os.environ["KUBECONFIG"] == path
        cfg_path = Path(path)
        assert cfg_path.exists()
        assert (cfg_path.stat().st_mode & 0o777) == 0o600
        parsed = json.loads(cfg_path.read_text())
        assert parsed["clusters"][0]["cluster"]["server"] == f"{base}/environments/dev/k8s"
        assert parsed["users"][0]["user"] == {"tokenFile": str(token_file)}

    assert os.environ["KUBECONFIG"] == "/original/kubeconfig"
    assert not Path(path).exists()

    explicit = AsyncClient(url=served.url, token=served.token)
    with explicit.environment_kubeconfig(
        "dev", namespace="team-b", set_env=False, ca_cert="/etc/ssl/custom-ca.crt"
    ) as path2:
        assert os.environ["KUBECONFIG"] == "/original/kubeconfig"
        parsed2 = json.loads(Path(path2).read_text())
        assert (
            parsed2["clusters"][0]["cluster"]["server"]
            == f"{base}/namespaces/team-b/environments/dev/k8s"
        )
        assert (
            parsed2["clusters"][0]["cluster"]["certificate-authority"]
            == "/etc/ssl/custom-ca.crt"
        )
        assert parsed2["users"][0]["user"] == {"token": served.token}
    assert not Path(path2).exists()


@pytest.mark.parametrize("cancel_with_run", [False, True])
def test_submit_keeps_the_same_lifetime_policy_in_plan_and_submit(cancel_with_run: bool) -> None:
    calls: list[tuple[str, dict[str, Any]]] = []

    def respond(tool: str, args: dict[str, Any]) -> dict[str, Any]:
        calls.append((tool, args))
        return {"status": "ok", "plan_hash": "abc"}

    with mcp_stub(respond) as url:
        client = Client(url=url, token="t")
        client.submit("gpu", {"metadata": {"name": "train"}}, cancel_with_run=cancel_with_run)
        async def run_async() -> None:
            client = AsyncClient(url=url, token="t")
            await client.submit("gpu", {"metadata": {"name": "train"}}, cancel_with_run=cancel_with_run)
        asyncio.run(run_async())
    assert [tool for tool, _ in calls] == ["workload_plan", "workload_submit"] * 2
    for tool, args in calls:
        assert args.get("cancel_with_run") is (True if cancel_with_run else None)
        assert ("cancel_with_run" in args) == cancel_with_run
        if tool == "workload_submit":
            assert args["plan_hash"] == "abc"


@pytest.mark.parametrize("cancel_with_run", [False, True])
def test_run_and_serving_forward_lifetime_policy(cancel_with_run: bool) -> None:
    calls: list[dict[str, Any]] = []

    def respond(tool: str, args: dict[str, Any]) -> dict[str, Any]:
        if tool in ("workload_plan", "workload_submit"):
            calls.append(args)
            return {"status": "ok", "plan_hash": "abc", "name": "work",
                    "service": {"host": "work.team.svc", "ports": [8000]}}
        if tool == "workload_status":
            return {"status": "ok", "wait": {"ended": "reached"}}
        if tool == "workload_logs":
            return {"status": "ok", "logs": [{"log": "done"}]}
        if tool == "workload_delete":
            return {"status": "ok"}
        raise AssertionError(tool)

    manifest = {"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": "work"}}
    with mcp_stub(respond) as url:
        client = Client(url=url, token="t")
        assert client.run("gpu", manifest, cancel_with_run=cancel_with_run) == "done"
        with client.serving("gpu", manifest, 8000, cancel_with_run=cancel_with_run) as endpoint:
            assert endpoint == "http://work.team.svc:8000"

        async def run_async() -> None:
            client = AsyncClient(url=url, token="t")
            assert await client.run("gpu", manifest, cancel_with_run=cancel_with_run) == "done"
            async with client.serving("gpu", manifest, 8000, cancel_with_run=cancel_with_run) as endpoint:
                assert endpoint == "http://work.team.svc:8000"

        asyncio.run(run_async())
    assert len(calls) == 8
    for args in calls:
        assert ("cancel_with_run" in args) == cancel_with_run
        assert args.get("cancel_with_run", False) == cancel_with_run
