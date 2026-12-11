#!/bin/sh
# One stand-in for every task, named by its first argument. Each prints its output as JSON.
exec python3 - "$1" <<'PY'
import json, os, pathlib, sys

role = sys.argv[1]
inputs = json.loads(os.environ.get("CRUCIBLE_INPUTS", "{}"))
queued = pathlib.Path(".queued")


def emit(value, code=0):
    print(json.dumps(value))
    sys.exit(code)


if role == "setup":
    queued.unlink(missing_ok=True)
    emit({"configs": ["small", "medium", "large"]})
if role == "step":
    n = (inputs.get("prev") or {}).get("n", 0) + 1
    emit({"n": n, "go": n < 3})
if role == "build":
    emit({"built": inputs["item"]})
if role == "score":
    item = inputs["item"]
    emit({"config": item, "score": len(item)})
if role == "pick":
    scores = inputs["trials"]["outputs"].values()
    emit({"best": max(scores, key=lambda t: t["score"])["config"]})
if role == "submit":
    if not queued.exists():
        queued.write_text("requeued\n")
        emit({"transient": True, "reason": "the queue dropped the job"}, 75)
    emit({"job": "job-1"})
if role == "wait":
    emit({"state": "done", "job": inputs["submit"]["job"]})
if role == "diagnose":
    emit({"saw": inputs["outcome"]})
if role == "cleanup":
    queued.unlink(missing_ok=True)
    emit({"cleaned": True})
emit({"unknown": role}, 2)
PY
