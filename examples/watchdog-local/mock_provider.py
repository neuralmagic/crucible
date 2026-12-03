#!/usr/bin/env python3
"""A scripted OpenAI Chat Completions provider for the watchdog demo.

It answers every chat completion with the same repair: `workflow.star` is replaced by the
version in `fixed/`. That is enough to exercise the watchdog's provider call, its draft save,
and the relaunch without a model or a cluster. Pass `--fix-dir DIR --fix-file FILE
--fix-match TEXT` to make a prompt containing TEXT get that file back instead, which is how a
second pack (such as the CI nightly sweep) can be demoed with its own scripted repair. Point
the controller at a real provider with `WATCHDOG_PROVIDER_URL` to let a model do the repair
instead.
"""

import argparse
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIX_DIR = None
FIX_FILE = "sweep.py"
FIX_MATCH = "ci-daily-sweep"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def _json(self, status, payload):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.rstrip("/") in ("/v1/models", "/models"):
            return self._json(200, {"object": "list", "data": [{"id": "mock-repair", "object": "model"}]})
        self._json(200, {"ok": True})

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        raw = self.rfile.read(length)
        if not self.path.endswith("/chat/completions"):
            return self._json(404, {"error": "not a chat completion"})
        try:
            request = json.loads(raw)
        except json.JSONDecodeError:
            request = {}
        prompt = "\n".join(
            str(message.get("content", ""))
            for message in request.get("messages", [])
            if isinstance(message, dict)
        )
        prompt_chars = len(prompt)
        if FIX_DIR is not None and FIX_MATCH in prompt:
            fixed = (FIX_DIR / FIX_FILE).read_text()
            file_name = FIX_FILE
            diagnosis = (
                "the sweep command exits before it prints its result; restore the known-good sweep.py"
            )
        else:
            fixed = (HERE / "fixed" / "workflow.star").read_text()
            file_name = "workflow.star"
            diagnosis = "the step command exits 1, so the run fails; make it print a JSON object"
        content = json.dumps(
            {"diagnosis": diagnosis, "files": {file_name: fixed}, "delete": []}
        )
        print(f"repair request ({prompt_chars} prompt chars) -> {file_name}", flush=True)
        self._json(
            200,
            {
                "id": "chatcmpl-watchdog-demo",
                "object": "chat.completion",
                "created": 0,
                "model": "mock-repair",
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": content},
                        "finish_reason": "stop",
                    }
                ],
                "usage": {
                    "prompt_tokens": max(1, prompt_chars // 4),
                    "completion_tokens": 64,
                    "cost_usd": 0.01,
                },
            },
        )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=18999)
    parser.add_argument("--fix-dir", type=Path)
    parser.add_argument("--fix-file", default="sweep.py")
    parser.add_argument("--fix-match", default="ci-daily-sweep")
    args = parser.parse_args()
    global FIX_DIR, FIX_FILE, FIX_MATCH
    FIX_DIR = args.fix_dir
    FIX_FILE = args.fix_file
    FIX_MATCH = args.fix_match
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(f"watchdog mock provider on http://127.0.0.1:{args.port}/v1", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
