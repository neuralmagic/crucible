"""Client for crucible-kueue, for a crucible run's command and evaluate tasks.

A pack that lists ``kueue`` in ``[workflow] servers`` gets the server's URL and a
token file in ``CRUCIBLE_TASK_SERVERS``. ``AsyncClient()`` reads both; every call
is checked by the server against the run's own Kubernetes RBAC.

``AsyncClient`` is for asyncio. ``Client`` has the same methods and blocks.
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import json
import os
import socket
import tempfile
import threading
import urllib.parse
from typing import (
    Any,
    AsyncIterator,
    Awaitable,
    Generic,
    Iterator,
    Literal,
    Optional,
    TypeVar,
)

from crucible_kueue._native import NativeClient, NativeError

__all__ = [
    "AsyncClient",
    "Client",
    "KueueError",
    "ToolError",
    "WorkloadFailed",
    "WorkloadStuck",
    "WaitTimeout",
    "NoResults",
    "Kind",
    "Until",
]

ENV_TUNNEL_PROXY = "CRUCIBLE_KUEUE_TUNNEL_PROXY"
ENV_CA_CERT = "CRUCIBLE_KUEUE_CA_CERT"
_DEFAULT_CA_PATHS = (
    "/etc/crucible-kueue/ca/ca.crt",
    "/var/run/secrets/kubernetes.io/serviceaccount/service-ca.crt",
)


def _connect_request(target_host: str, target_port: int, parsed: urllib.parse.ParseResult) -> bytes:
    lines = [
        f"CONNECT {target_host}:{target_port} HTTP/1.1",
        f"Host: {target_host}:{target_port}",
    ]
    if parsed.username is not None or parsed.password is not None:
        user = urllib.parse.unquote(parsed.username or "")
        password = urllib.parse.unquote(parsed.password or "")
        creds = base64.b64encode(f"{user}:{password}".encode("utf-8")).decode("ascii")
        lines.append(f"Proxy-Authorization: Basic {creds}")
    return ("\r\n".join(lines) + "\r\n\r\n").encode("ascii")


def _sync_copy(src: socket.socket, dst: socket.socket) -> None:
    try:
        while chunk := src.recv(65536):
            dst.sendall(chunk)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


@contextlib.contextmanager
def _tunnel_forwarder(
    target_host: str, target_port: int, proxy_url: str
) -> Iterator[str]:
    parsed = urllib.parse.urlparse(proxy_url)
    proxy_host = parsed.hostname
    proxy_port = parsed.port or (443 if parsed.scheme == "https" else 80)
    if not proxy_host:
        raise ValueError(f"invalid {ENV_TUNNEL_PROXY} URL: {proxy_url!r}")
    req_bytes = _connect_request(target_host, target_port, parsed)

    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(64)
    srv.settimeout(0.5)
    local_port = srv.getsockname()[1]
    stop = threading.Event()

    def handle_conn(cli: socket.socket) -> None:
        up: Optional[socket.socket] = None
        try:
            up = socket.create_connection((proxy_host, proxy_port), timeout=15)
            up.settimeout(None)
            up.sendall(req_bytes)
            buf = b""
            while b"\r\n\r\n" not in buf and len(buf) < 8192:
                chunk = up.recv(4096)
                if not chunk:
                    return
                buf += chunk
            head, _, rest = buf.partition(b"\r\n\r\n")
            first = head.split(b"\r\n", 1)[0].split()
            if len(first) < 2 or first[1] != b"200":
                return
            if rest:
                cli.sendall(rest)
            t1 = threading.Thread(target=_sync_copy, args=(cli, up), daemon=True)
            t2 = threading.Thread(target=_sync_copy, args=(up, cli), daemon=True)
            t1.start()
            t2.start()
            t1.join()
            t2.join()
        except OSError:
            pass
        finally:
            for s in (cli, up):
                if s is not None:
                    try:
                        s.close()
                    except OSError:
                        pass

    def accept_loop() -> None:
        while not stop.is_set():
            try:
                cli, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=handle_conn, args=(cli,), daemon=True).start()

    thread = threading.Thread(target=accept_loop, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{local_port}"
    finally:
        stop.set()
        try:
            srv.close()
        except OSError:
            pass
        thread.join(timeout=2)


Kind = Literal[
    "Job",
    "RayJob",
    "LeaderWorkerSet",
    "Deployment",
    "StatefulSet",
    "JobSet",
    "PyTorchJob",
    "LLMInferenceService",
]
Until = Literal["admitted", "running", "ready", "finished"]
Detail = Literal["summary", "full"]
ListFilter = Literal["mine", "managed", "all"]
Json = dict[str, Any]


class KueueError(Exception):
    """A call that did not answer ``ok``.

    ``kind`` is ``tool``, ``failed``, ``stuck``, ``wait_timeout``, ``no_results``,
    ``refused``, ``rpc``, ``not_granted``, ``token``, ``transport``, ``protocol``
    or ``write``.
    """

    def __init__(self, message: str, detail: Json) -> None:
        super().__init__(message)
        self.kind: str = detail.get("kind", "")
        self.detail = detail


class ToolError(KueueError):
    """The server answered a status other than ``ok``."""

    def __init__(self, message: str, detail: Json) -> None:
        super().__init__(message, detail)
        self.status: str = detail["status"]
        self.retryable: bool = detail["retryable"]
        self.body: Json = detail["body"]


class WorkloadFailed(KueueError):
    """The workload finished without succeeding, or ended before the point waited for.

    ``reason`` is Kueue's, such as ``BackoffLimitExceeded``; ``body`` is the last
    status report, whose ``problem_pods`` carry exit codes and messages.
    """

    def __init__(self, message: str, detail: Json) -> None:
        super().__init__(message, detail)
        self.reason: str = detail["reason"]
        self.body: Json = detail["body"]


class WorkloadStuck(KueueError):
    """A pod cannot start: its image cannot be pulled or its container cannot run.

    ``body`` is the last status report; ``problem_pods`` say why.
    """

    def __init__(self, message: str, detail: Json) -> None:
        super().__init__(message, detail)
        self.body: Json = detail["body"]


class WaitTimeout(KueueError):
    """The workload did not reach the point waited for in time."""

    def __init__(self, message: str, detail: Json) -> None:
        super().__init__(message, detail)
        self.body: Json = detail["body"]


class NoResults(KueueError):
    """The Job's result files are not collected.

    ``state`` is ``pending`` (its containers have not exited), ``refused`` (the
    files total more than the server takes from one pod) or ``failed``; ``body``
    is what ``workload_results`` answered, with the list of files when there is
    one.
    """

    def __init__(self, message: str, detail: Json) -> None:
        super().__init__(message, detail)
        self.state: str = detail["state"]
        self.body: Json = detail["body"]


_ERRORS: dict[str, type[KueueError]] = {
    "tool": ToolError,
    "failed": WorkloadFailed,
    "stuck": WorkloadStuck,
    "wait_timeout": WaitTimeout,
    "no_results": NoResults,
}


def _raised(error: NativeError) -> KueueError:
    message, detail = error.args
    parsed: Json = json.loads(detail)
    return _ERRORS.get(parsed.get("kind", ""), KueueError)(message, parsed)


def _given(**arguments: Any) -> Json:
    return {key: value for key, value in arguments.items() if value is not None}


R = TypeVar("R")

_EPOCH = "1970-01-01T00:00:00Z"
_MAX_LOG_BYTES = 1024 * 1024


class _LogCursor:
    def __init__(self) -> None:
        self._seen: dict[str, tuple[str, set[str]]] = {}
        self.since: str = _EPOCH

    def consume(self, reply: Json) -> Iterator[tuple[str, str]]:
        for entry in reply["logs"]:
            pod = entry["pod"]
            last, at_last = self._seen.get(pod, ("", set()))
            for line in entry.get("log", "").split("\n"):
                line = line.removesuffix("\r")
                if not line:
                    continue
                stamp = line.split(" ", 1)[0]
                if stamp < last or (stamp == last and line in at_last):
                    continue
                if stamp != last:
                    last, at_last = stamp, set()
                at_last.add(line)
                yield pod, line
            self._seen[pod] = (last, at_last)
        stamps = [last for last, _ in self._seen.values() if last]
        self.since = max(stamps) if stamps else _EPOCH


def _open_log_file(dest: os.PathLike[str] | str) -> Any:
    path = os.fspath(dest)
    parent = os.path.dirname(path)
    if parent:
        os.makedirs(parent, exist_ok=True)
    return open(path, "w", encoding="utf-8", buffering=1)


def _native(
    server: str, url: Optional[str], token: Optional[str], token_file: Optional[str]
) -> NativeClient:
    try:
        if url is None:
            if token is not None or token_file is not None:
                raise ValueError("token and token_file need url")
            return NativeClient.from_env(server)
        return NativeClient(url, token=token, token_file=token_file)
    except NativeError as error:
        raise _raised(error) from None


def _environment_proxy_url(
    base_url: str, name: str, namespace: Optional[str]
) -> str:
    parsed = urllib.parse.urlsplit(base_url)
    path = parsed.path.rstrip("/")
    if path.endswith("/mcp"):
        path = path[: -len("/mcp")]
    quoted_name = urllib.parse.quote(name, safe="")
    if namespace:
        quoted_ns = urllib.parse.quote(namespace, safe="")
        suffix = f"/namespaces/{quoted_ns}/environments/{quoted_name}/k8s"
    else:
        suffix = f"/environments/{quoted_name}/k8s"
    return urllib.parse.urlunsplit(
        (parsed.scheme, parsed.netloc, f"{path}{suffix}", "", "")
    )


def _resolve_ca_cert(
    server: str, ca_cert: Optional[os.PathLike[str] | str]
) -> Optional[str]:
    if ca_cert is not None:
        return os.fspath(ca_cert)
    env_ca = os.environ.get(ENV_CA_CERT, "").strip()
    if env_ca:
        return env_ca
    parsed = urllib.parse.urlsplit(server)
    host = (parsed.hostname or "").lower()
    if parsed.scheme == "https" and (
        host.endswith(".svc") or host.endswith(".svc.cluster.local")
    ):
        for candidate in _DEFAULT_CA_PATHS:
            if os.path.isfile(candidate):
                return candidate
    return None


def _kubeconfig_payload(
    server: str,
    *,
    token: Optional[str],
    token_file: Optional[str],
    ca_cert: Optional[str] = None,
) -> str:
    cluster: dict[str, Any] = {"server": server}
    if ca_cert is not None:
        cluster["certificate-authority"] = ca_cert
    user: dict[str, Any] = {}
    if token_file is not None:
        user["tokenFile"] = token_file
    elif token is not None:
        user["token"] = token
    config = {
        "apiVersion": "v1",
        "kind": "Config",
        "current-context": "environment",
        "clusters": [{"name": "environment", "cluster": cluster}],
        "users": [{"name": "crucible", "user": user}],
        "contexts": [
            {
                "name": "environment",
                "context": {"cluster": "environment", "user": "crucible"},
            }
        ],
    }
    return json.dumps(config, indent=2) + "\n"


@contextlib.contextmanager
def _environment_kubeconfig(
    native: NativeClient,
    name: str,
    namespace: Optional[str] = None,
    *,
    set_env: bool = True,
    ca_cert: Optional[os.PathLike[str] | str] = None,
) -> Iterator[str]:
    server = _environment_proxy_url(native.url(), name, namespace)
    payload = _kubeconfig_payload(
        server,
        token=native.static_token(),
        token_file=native.token_file(),
        ca_cert=_resolve_ca_cert(server, ca_cert),
    )
    fd, path = tempfile.mkstemp(prefix="crucible-env-", suffix=".kubeconfig")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(payload)
    except BaseException:
        try:
            os.unlink(path)
        except OSError:
            pass
        raise
    previous = os.environ.get("KUBECONFIG")
    if set_env:
        os.environ["KUBECONFIG"] = path
    try:
        yield path
    finally:
        if set_env:
            if previous is None:
                os.environ.pop("KUBECONFIG", None)
            else:
                os.environ["KUBECONFIG"] = previous
        try:
            os.unlink(path)
        except OSError:
            pass


class _Tools(Generic[R]):
    """The server's tools, each a call that answers ``R``."""

    def call(self, tool: str, **arguments: Any) -> R:
        """Call ``tool`` and answer its result. Arguments left ``None`` are not sent."""
        raise NotImplementedError

    def whoami(self, namespace: Optional[str] = None) -> R:
        return self.call("whoami", namespace=namespace)

    def queues_list(self, namespace: Optional[str] = None) -> R:
        return self.call("queues_list", namespace=namespace)

    def queue_describe(self, queue: str, namespace: Optional[str] = None) -> R:
        return self.call("queue_describe", queue=queue, namespace=namespace)

    def hardware_describe(self, queue: str, namespace: Optional[str] = None) -> R:
        return self.call("hardware_describe", queue=queue, namespace=namespace)

    def workload_plan(
        self,
        queue: Optional[str],
        manifest: Json,
        namespace: Optional[str] = None,
        expose: Optional[list[int]] = None,
        results: Optional[str] = None,
        environment: Optional[str] = None,
        cancel_with_run: bool = False,
    ) -> R:
        return self.call(
            "workload_plan",
            queue=queue,
            manifest=manifest,
            namespace=namespace,
            expose=expose,
            results=results,
            environment=environment,
            cancel_with_run=True if cancel_with_run else None,
        )

    def workload_submit(
        self,
        queue: Optional[str],
        manifest: Json,
        plan_hash: str,
        namespace: Optional[str] = None,
        expose: Optional[list[int]] = None,
        results: Optional[str] = None,
        environment: Optional[str] = None,
        cancel_with_run: bool = False,
    ) -> R:
        return self.call(
            "workload_submit",
            queue=queue,
            manifest=manifest,
            plan_hash=plan_hash,
            namespace=namespace,
            expose=expose,
            results=results,
            environment=environment,
            cancel_with_run=True if cancel_with_run else None,
        )

    def workload_status(
        self,
        kind: Kind,
        name: str,
        *,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
        detail: Optional[Detail] = None,
        until: Optional[Until] = None,
        timeout_seconds: Optional[int] = None,
    ) -> R:
        return self.call(
            "workload_status",
            kind=kind,
            name=name,
            namespace=namespace,
            environment=environment,
            detail=detail,
            until=until,
            timeout_seconds=timeout_seconds,
        )

    def workload_list(
        self, namespace: Optional[str] = None, filter: Optional[ListFilter] = None
    ) -> R:
        return self.call("workload_list", namespace=namespace, filter=filter)

    def workload_logs(
        self,
        kind: Kind,
        name: str,
        *,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
        pod: Optional[str] = None,
        container: Optional[str] = None,
        tail_lines: Optional[int] = None,
        since_seconds: Optional[int] = None,
        grep: Optional[str] = None,
        max_bytes: Optional[int] = None,
        previous: Optional[bool] = None,
        follow_seconds: Optional[int] = None,
        since_time: Optional[str] = None,
        timestamps: Optional[bool] = None,
    ) -> R:
        return self.call(
            "workload_logs",
            kind=kind,
            name=name,
            namespace=namespace,
            environment=environment,
            pod=pod,
            container=container,
            tail_lines=tail_lines,
            since_seconds=since_seconds,
            grep=grep,
            max_bytes=max_bytes,
            previous=previous,
            follow_seconds=follow_seconds,
            since_time=since_time,
            timestamps=timestamps,
        )

    def workload_results(
        self,
        kind: Kind,
        name: str,
        *,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
        pod: Optional[str] = None,
        paths: Optional[list[str]] = None,
        all: Optional[bool] = None,
        max_bytes: Optional[int] = None,
    ) -> R:
        return self.call(
            "workload_results",
            kind=kind,
            name=name,
            namespace=namespace,
            environment=environment,
            pod=pod,
            paths=paths,
            all=all,
            max_bytes=max_bytes,
        )

    def workload_scale(
        self,
        kind: Kind,
        name: str,
        replicas: int,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
    ) -> R:
        return self.call(
            "workload_scale",
            kind=kind,
            name=name,
            replicas=replicas,
            namespace=namespace,
            environment=environment,
        )

    def workload_stop(
        self,
        kind: Kind,
        name: str,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
    ) -> R:
        return self.call(
            "workload_stop", kind=kind, name=name, namespace=namespace, environment=environment
        )

    def workload_resume(
        self,
        kind: Kind,
        name: str,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
    ) -> R:
        return self.call(
            "workload_resume", kind=kind, name=name, namespace=namespace, environment=environment
        )

    def workload_delete(
        self,
        kind: Kind,
        name: str,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
    ) -> R:
        return self.call(
            "workload_delete", kind=kind, name=name, namespace=namespace, environment=environment
        )

    def environment_create(
        self,
        name: str,
        queue: str,
        duration_seconds: Optional[int] = None,
        namespace: Optional[str] = None,
    ) -> R:
        return self.call(
            "environment_create",
            name=name,
            queue=queue,
            duration_seconds=duration_seconds,
            namespace=namespace,
        )

    def environment_status(self, name: str, namespace: Optional[str] = None) -> R:
        return self.call("environment_status", name=name, namespace=namespace)

    def environment_apply(
        self, name: str, objects: list[Json], namespace: Optional[str] = None
    ) -> R:
        return self.call(
            "environment_apply", name=name, objects=objects, namespace=namespace
        )

    def environment_delete(self, name: str, namespace: Optional[str] = None) -> R:
        return self.call("environment_delete", name=name, namespace=namespace)


class AsyncClient(_Tools[Awaitable[Json]]):
    """crucible-kueue as this task reaches it, for asyncio.

    With no arguments, the server granted under ``server`` in
    ``CRUCIBLE_TASK_SERVERS``. Outside a run, pass ``url`` and one of ``token``
    and ``token_file``. Every method answers an awaitable.
    """

    def __init__(
        self,
        server: str = "kueue",
        *,
        url: Optional[str] = None,
        token: Optional[str] = None,
        token_file: Optional[str] = None,
    ) -> None:
        self._native = _native(server, url, token, token_file)

    def call(self, tool: str, **arguments: Any) -> Awaitable[Json]:
        return self._call(tool, _given(**arguments))

    async def _call(self, tool: str, arguments: Json) -> Json:
        try:
            return json.loads(await self._native.call(tool, json.dumps(arguments)))
        except NativeError as error:
            raise _raised(error) from None

    async def submit(
        self,
        queue: str,
        manifest: Json,
        namespace: Optional[str] = None,
        expose: Optional[list[int]] = None,
        results: Optional[str] = None,
        environment: Optional[str] = None,
        cancel_with_run: bool = False,
    ) -> Json:
        """Plan ``manifest`` and submit it under the hash the plan answered.

        ``expose`` lists ports of a Job, Deployment, StatefulSet or LeaderWorkerSet
        to reach in the cluster. The reply's ``service`` then holds ``host`` and
        ``ports``; the Service is deleted with the workload.

        ``results`` names a directory in a Job's containers whose files
        ``results()`` fetches once the Job has finished. With ``cancel_with_run``,
        the controller deletes the workload when its run ends; collect results first.
        """
        plan = await self.workload_plan(
            queue, manifest, namespace, expose, results, environment, cancel_with_run
        )
        return await self.workload_submit(
            queue, manifest, plan["plan_hash"], namespace, expose, results,
            environment, cancel_with_run,
        )

    async def results(
        self,
        kind: Kind,
        name: str,
        dest: os.PathLike[str] | str,
        *,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
        pod: Optional[str] = None,
    ) -> list[str]:
        """Write the files a Job left in its results directory below ``dest``.

        Answers their paths relative to ``dest``. The Job must have been
        submitted with ``results`` and have finished, passed or failed; the
        files come from its newest pod unless ``pod`` names one. Every file is
        written whole: the archive streams to disk and its digest is checked
        before it is unpacked. Raises ``NoResults`` when they are not collected.
        The server keeps them until the Job is deleted.
        """
        try:
            return json.loads(
                await self._native.results(
                    kind, name, os.fspath(dest), namespace, environment, pod
                )
            )
        except NativeError as error:
            raise _raised(error) from None

    async def wait(
        self,
        kind: Kind,
        name: str,
        until: Until = "finished",
        *,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
        timeout: float = 3600.0,
    ) -> Json:
        """Wait up to ``timeout`` seconds for the workload to reach ``until``.

        Raises ``WorkloadFailed`` when it finishes without succeeding or ends
        short of ``until``, ``WorkloadStuck`` when a pod cannot start, and
        ``WaitTimeout`` when time runs out. Cancelling the wait leaves the
        workload as it is.
        """
        try:
            return json.loads(
                await self._native.wait(
                    kind, name, until, namespace, environment, timeout
                )
            )
        except NativeError as error:
            raise _raised(error) from None


    async def run(
        self,
        queue: str,
        manifest: Json,
        *,
        namespace: Optional[str] = None,
        timeout: float = 3600.0,
        grep: Optional[str] = None,
        max_bytes: int = _MAX_LOG_BYTES,
        results: Optional[str] = None,
        cancel_with_run: bool = False,
    ) -> str:
        """Run a Job (or other batch workload) to its end and answer its log.

        Raises ``WorkloadFailed`` when it fails, ``WorkloadStuck`` when it cannot
        start and ``WaitTimeout`` when ``timeout`` passes; each carries the last
        status in ``body``. With ``results``, ``results()`` then fetches the
        files a Job left in that directory, whether it passed or failed.
        """
        job = await self.submit(
            queue, manifest, namespace, results=results, cancel_with_run=cancel_with_run
        )
        kind, name = manifest["kind"], job["name"]
        await self.wait(kind, name, "finished", namespace=namespace, timeout=timeout)
        logs = await self.workload_logs(
            kind, name, namespace=namespace, grep=grep, max_bytes=max_bytes
        )
        return "\n".join(entry.get("log", "") for entry in logs["logs"])

    @contextlib.asynccontextmanager
    async def tunnel(
        self,
        host: str,
        port: int,
        *,
        proxy_url: Optional[str] = None,
    ) -> AsyncIterator[str]:
        """Open a local loopback forwarder to a SPIRE-tunneled Kueue Service."""
        proxy = proxy_url or os.environ.get(ENV_TUNNEL_PROXY)
        if not proxy:
            raise RuntimeError(
                f"{ENV_TUNNEL_PROXY} is not set; pass proxy_url or run on a SPIRE-tunneled cluster"
            )
        with _tunnel_forwarder(host, port, proxy) as url:
            yield url

    @contextlib.asynccontextmanager
    async def serving(
        self,
        queue: str,
        manifest: Json,
        port: int,
        *,
        namespace: Optional[str] = None,
        timeout: float = 3600.0,
        log_file: Optional[os.PathLike[str] | str] = None,
        cancel_with_run: bool = False,
    ) -> AsyncIterator[str]:
        """Serve a Job, Deployment, StatefulSet or LeaderWorkerSet and yield its URL.

        ``async with kueue.serving(queue, manifest, 8000) as url:`` waits until
        the workload is ready, yields a reachable ``http://...`` URL (opening a
        local loopback forwarder automatically when SPIRE tunneling is active),
        and deletes the workload and its Service on the way out, whatever
        happened inside. With ``log_file``, captures the workload's logs to
        that path from submission until exit.
        """
        served = await self.submit(
            queue, manifest, namespace, expose=[port], cancel_with_run=cancel_with_run
        )
        kind, name = manifest["kind"], served["name"]
        service = served["service"]
        host = service["host"]
        proxy = os.environ.get(ENV_TUNNEL_PROXY) if service.get("tunnel_port") else None
        try:
            if log_file is not None:
                async with self.capture_logs(
                    kind, name, log_file, namespace=namespace
                ):
                    await self.wait(
                        kind, name, "ready", namespace=namespace, timeout=timeout
                    )
                    if proxy:
                        with _tunnel_forwarder(host, port, proxy) as url:
                            yield url
                    else:
                        yield f"http://{host}:{port}"
            else:
                await self.wait(
                    kind, name, "ready", namespace=namespace, timeout=timeout
                )
                if proxy:
                    with _tunnel_forwarder(host, port, proxy) as url:
                        yield url
                else:
                    yield f"http://{host}:{port}"
        finally:
            await self.workload_delete(kind, name, namespace)

    async def follow_logs(
        self,
        kind: Kind,
        name: str,
        *,
        namespace: Optional[str] = None,
        container: Optional[str] = None,
        window_seconds: int = 30,
    ) -> AsyncIterator[tuple[str, str]]:
        """Yield ``(pod, line)`` for each line the workload's pods write, once each.

        It reads from the start of each pod's log and keeps going, a pod that
        crashes and is replaced included, until the workload is gone or the
        caller stops iterating. Each line starts with the time it was written.
        """
        cursor = _LogCursor()
        while True:
            try:
                reply = await self.workload_logs(
                    kind,
                    name,
                    namespace=namespace,
                    container=container,
                    follow_seconds=window_seconds,
                    since_time=cursor.since,
                    timestamps=True,
                    max_bytes=_MAX_LOG_BYTES,
                )
            except ToolError as error:
                if error.status == "not_found":
                    return
                raise
            for item in cursor.consume(reply):
                yield item

    @contextlib.asynccontextmanager
    async def capture_logs(
        self,
        kind: Kind,
        name: str,
        dest: Optional[os.PathLike[str] | str] = None,
        *,
        namespace: Optional[str] = None,
        container: Optional[str] = None,
        window_seconds: int = 30,
    ) -> AsyncIterator[list[tuple[str, str]]]:
        """Follow the workload's logs in the background for the life of the block.

        When ``dest`` is given, writes ``<pod> <line>`` lines to that file as
        they arrive. Otherwise appends ``(pod, line)`` pairs to the yielded list.
        """
        captured: list[tuple[str, str]] = []
        handle = _open_log_file(dest) if dest is not None else None
        cursor = _LogCursor()

        def emit(reply: Json) -> None:
            for pod, line in cursor.consume(reply):
                if handle is not None:
                    handle.write(f"{pod} {line}\n")
                else:
                    captured.append((pod, line))

        async def pump() -> None:
            while True:
                try:
                    reply = await self.workload_logs(
                        kind,
                        name,
                        namespace=namespace,
                        container=container,
                        follow_seconds=window_seconds,
                        since_time=cursor.since,
                        timestamps=True,
                        max_bytes=_MAX_LOG_BYTES,
                    )
                except ToolError as error:
                    if error.status == "not_found":
                        return
                    raise
                emit(reply)

        task = asyncio.create_task(pump())
        body_failed = False
        try:
            yield captured
        except BaseException:
            body_failed = True
            raise
        finally:
            task.cancel()
            try:
                await task
            except asyncio.CancelledError:
                pass
            except Exception:
                if not body_failed:
                    if handle is not None:
                        handle.close()
                    raise
            try:
                reply = await self.workload_logs(
                    kind,
                    name,
                    namespace=namespace,
                    container=container,
                    since_time=cursor.since,
                    timestamps=True,
                    max_bytes=_MAX_LOG_BYTES,
                )
            except ToolError as error:
                if error.status != "not_found" and not body_failed:
                    if handle is not None:
                        handle.close()
                    raise
            else:
                emit(reply)
            if handle is not None:
                handle.close()

    @contextlib.contextmanager
    def environment_kubeconfig(
        self,
        name: str,
        namespace: Optional[str] = None,
        *,
        set_env: bool = True,
        ca_cert: Optional[os.PathLike[str] | str] = None,
    ) -> Iterator[str]:
        """Write a temporary kubeconfig pointing ``kubectl`` and ``helm`` at the
        authenticated Kubernetes API proxy for environment ``name``.

        Sets ``KUBECONFIG`` for the life of the ``with`` block when ``set_env``
        is true, then restores it and deletes the temporary file on exit.
        """
        with _environment_kubeconfig(
            self._native, name, namespace, set_env=set_env, ca_cert=ca_cert
        ) as path:
            yield path


class Client(_Tools[Json]):
    """``AsyncClient`` for code with no event loop: every method blocks."""

    def __init__(
        self,
        server: str = "kueue",
        *,
        url: Optional[str] = None,
        token: Optional[str] = None,
        token_file: Optional[str] = None,
    ) -> None:
        self._native = _native(server, url, token, token_file)

    def call(self, tool: str, **arguments: Any) -> Json:
        try:
            return json.loads(
                self._native.call_blocking(tool, json.dumps(_given(**arguments)))
            )
        except NativeError as error:
            raise _raised(error) from None

    def submit(
        self,
        queue: str,
        manifest: Json,
        namespace: Optional[str] = None,
        expose: Optional[list[int]] = None,
        results: Optional[str] = None,
        environment: Optional[str] = None,
        cancel_with_run: bool = False,
    ) -> Json:
        """Plan ``manifest`` and submit it under the hash the plan answered.

        ``expose`` lists ports of a Job, Deployment, StatefulSet or LeaderWorkerSet
        to reach in the cluster. The reply's ``service`` then holds ``host`` and
        ``ports``; the Service is deleted with the workload.

        ``results`` names a directory in a Job's containers whose files
        ``results()`` fetches once the Job has finished. With ``cancel_with_run``,
        the controller deletes the workload when its run ends; collect results first.
        """
        plan = self.workload_plan(
            queue, manifest, namespace, expose, results, environment, cancel_with_run
        )
        return self.workload_submit(
            queue, manifest, plan["plan_hash"], namespace, expose, results,
            environment, cancel_with_run,
        )

    def results(
        self,
        kind: Kind,
        name: str,
        dest: os.PathLike[str] | str,
        *,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
        pod: Optional[str] = None,
    ) -> list[str]:
        """Write the files a Job left in its results directory below ``dest``.

        Answers their paths relative to ``dest``. The Job must have been
        submitted with ``results`` and have finished, passed or failed; the
        files come from its newest pod unless ``pod`` names one. Every file is
        written whole: the archive streams to disk and its digest is checked
        before it is unpacked. Raises ``NoResults`` when they are not collected.
        The server keeps them until the Job is deleted.
        """
        try:
            return json.loads(
                self._native.results_blocking(
                    kind, name, os.fspath(dest), namespace, environment, pod
                )
            )
        except NativeError as error:
            raise _raised(error) from None

    def wait(
        self,
        kind: Kind,
        name: str,
        until: Until = "finished",
        *,
        namespace: Optional[str] = None,
        environment: Optional[str] = None,
        timeout: float = 3600.0,
    ) -> Json:
        """Wait up to ``timeout`` seconds for the workload to reach ``until``.

        Raises ``WorkloadFailed`` when it finishes without succeeding or ends
        short of ``until``, ``WorkloadStuck`` when a pod cannot start, and
        ``WaitTimeout`` when time runs out.
        """
        try:
            return json.loads(
                self._native.wait_blocking(
                    kind, name, until, namespace, environment, timeout
                )
            )
        except NativeError as error:
            raise _raised(error) from None

    def run(
        self,
        queue: str,
        manifest: Json,
        *,
        namespace: Optional[str] = None,
        timeout: float = 3600.0,
        grep: Optional[str] = None,
        max_bytes: int = _MAX_LOG_BYTES,
        results: Optional[str] = None,
        cancel_with_run: bool = False,
    ) -> str:
        """Run a Job (or other batch workload) to its end and answer its log.

        Raises ``WorkloadFailed`` when it fails, ``WorkloadStuck`` when it cannot
        start and ``WaitTimeout`` when ``timeout`` passes; each carries the last
        status in ``body``. With ``results``, ``results()`` then fetches the
        files a Job left in that directory, whether it passed or failed.
        """
        job = self.submit(
            queue, manifest, namespace, results=results, cancel_with_run=cancel_with_run
        )
        kind, name = manifest["kind"], job["name"]
        self.wait(kind, name, "finished", namespace=namespace, timeout=timeout)
        logs = self.workload_logs(
            kind, name, namespace=namespace, grep=grep, max_bytes=max_bytes
        )
        return "\n".join(entry.get("log", "") for entry in logs["logs"])

    @contextlib.contextmanager
    def tunnel(
        self,
        host: str,
        port: int,
        *,
        proxy_url: Optional[str] = None,
    ) -> Iterator[str]:
        """Open a local loopback forwarder to a SPIRE-tunneled Kueue Service."""
        proxy = proxy_url or os.environ.get(ENV_TUNNEL_PROXY)
        if not proxy:
            raise RuntimeError(
                f"{ENV_TUNNEL_PROXY} is not set; pass proxy_url or run on a SPIRE-tunneled cluster"
            )
        with _tunnel_forwarder(host, port, proxy) as url:
            yield url

    @contextlib.contextmanager
    def serving(
        self,
        queue: str,
        manifest: Json,
        port: int,
        *,
        namespace: Optional[str] = None,
        timeout: float = 3600.0,
        log_file: Optional[os.PathLike[str] | str] = None,
        cancel_with_run: bool = False,
    ) -> Iterator[str]:
        """Serve a Job, Deployment, StatefulSet or LeaderWorkerSet and yield its URL.

        ``with kueue.serving(queue, manifest, 8000) as url:`` waits until the
        workload is ready, yields a reachable ``http://...`` URL (opening a
        local loopback forwarder automatically when SPIRE tunneling is active),
        and deletes the workload and its Service on the way out, whatever
        happened inside. With ``log_file``, captures the workload's logs to
        that path from submission until exit.
        """
        served = self.submit(
            queue, manifest, namespace, expose=[port], cancel_with_run=cancel_with_run
        )
        kind, name = manifest["kind"], served["name"]
        service = served["service"]
        host = service["host"]
        proxy = os.environ.get(ENV_TUNNEL_PROXY) if service.get("tunnel_port") else None
        try:
            if log_file is not None:
                with self.capture_logs(kind, name, log_file, namespace=namespace):
                    self.wait(
                        kind, name, "ready", namespace=namespace, timeout=timeout
                    )
                    if proxy:
                        with _tunnel_forwarder(host, port, proxy) as url:
                            yield url
                    else:
                        yield f"http://{host}:{port}"
            else:
                self.wait(kind, name, "ready", namespace=namespace, timeout=timeout)
                if proxy:
                    with _tunnel_forwarder(host, port, proxy) as url:
                        yield url
                else:
                    yield f"http://{host}:{port}"
        finally:
            self.workload_delete(kind, name, namespace)

    def follow_logs(
        self,
        kind: Kind,
        name: str,
        *,
        namespace: Optional[str] = None,
        container: Optional[str] = None,
        window_seconds: int = 30,
    ) -> Iterator[tuple[str, str]]:
        """Yield ``(pod, line)`` for each line the workload's pods write, once each.

        It reads from the start of each pod's log and keeps going, a pod that
        crashes and is replaced included, until the workload is gone or the
        caller stops iterating. Each line starts with the time it was written.
        """
        cursor = _LogCursor()
        while True:
            try:
                reply = self.workload_logs(
                    kind,
                    name,
                    namespace=namespace,
                    container=container,
                    follow_seconds=window_seconds,
                    since_time=cursor.since,
                    timestamps=True,
                    max_bytes=_MAX_LOG_BYTES,
                )
            except ToolError as error:
                if error.status == "not_found":
                    return
                raise
            yield from cursor.consume(reply)

    @contextlib.contextmanager
    def capture_logs(
        self,
        kind: Kind,
        name: str,
        dest: Optional[os.PathLike[str] | str] = None,
        *,
        namespace: Optional[str] = None,
        container: Optional[str] = None,
        window_seconds: int = 30,
    ) -> Iterator[list[tuple[str, str]]]:
        """Follow the workload's logs in the background for the life of the block.

        When ``dest`` is given, writes ``<pod> <line>`` lines to that file as
        they arrive. Otherwise appends ``(pod, line)`` pairs to the yielded list.
        """
        captured: list[tuple[str, str]] = []
        handle = _open_log_file(dest) if dest is not None else None
        cursor = _LogCursor()
        stop = threading.Event()
        lock = threading.Lock()
        closed = False
        failure: list[BaseException] = []

        def emit(reply: Json) -> bool:
            with lock:
                if closed:
                    return False
                for pod, line in cursor.consume(reply):
                    if handle is not None:
                        handle.write(f"{pod} {line}\n")
                    else:
                        captured.append((pod, line))
                return True

        def pump() -> None:
            try:
                while not stop.is_set():
                    with lock:
                        since = cursor.since
                    try:
                        reply = self.workload_logs(
                            kind,
                            name,
                            namespace=namespace,
                            container=container,
                            follow_seconds=window_seconds,
                            since_time=since,
                            timestamps=True,
                            max_bytes=_MAX_LOG_BYTES,
                        )
                    except ToolError as error:
                        if error.status == "not_found":
                            return
                        raise
                    if not emit(reply):
                        return
            except BaseException as error:
                if not stop.is_set():
                    failure.append(error)

        thread = threading.Thread(target=pump, daemon=True)
        thread.start()
        body_failed = False
        try:
            yield captured
        except BaseException:
            body_failed = True
            raise
        finally:
            stop.set()
            thread.join(timeout=1.0)
            with lock:
                since = cursor.since
            try:
                reply = self.workload_logs(
                    kind,
                    name,
                    namespace=namespace,
                    container=container,
                    since_time=since,
                    timestamps=True,
                    max_bytes=_MAX_LOG_BYTES,
                )
            except ToolError as error:
                if error.status != "not_found":
                    failure.append(error)
            else:
                emit(reply)
            with lock:
                closed = True
                if handle is not None:
                    handle.close()
            if not body_failed and failure:
                raise failure[0]

    @contextlib.contextmanager
    def environment_kubeconfig(
        self,
        name: str,
        namespace: Optional[str] = None,
        *,
        set_env: bool = True,
        ca_cert: Optional[os.PathLike[str] | str] = None,
    ) -> Iterator[str]:
        """Write a temporary kubeconfig pointing ``kubectl`` and ``helm`` at the
        authenticated Kubernetes API proxy for environment ``name``.

        Sets ``KUBECONFIG`` for the life of the ``with`` block when ``set_env``
        is true, then restores it and deletes the temporary file on exit.
        """
        with _environment_kubeconfig(
            self._native, name, namespace, set_env=set_env, ca_cert=ca_cert
        ) as path:
            yield path
