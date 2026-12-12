import json
import os
import sys
from pathlib import Path

scenario = json.loads(Path("scenario.json").read_text())
inputs = json.loads(os.environ.get("CRUCIBLE_INPUTS", "{}"))
operation = sys.argv[1]
failed = False
if operation == "discover":
    output = {"variants": scenario["variants"]}
elif operation == "baseline":
    output = {"base": scenario["base"]}
elif operation == "score":
    output = {"score": inputs["baseline"]["base"] + {"tiny": 1, "small": 2, "large": 5}[inputs["item"]]}
elif operation == "label":
    output = {"variant": inputs["item"]}
elif operation == "best":
    values = inputs["trials"]["outputs"]
    name = max(values, key=lambda name: values[name]["score"])
    output = {"kept": [{"task": f"trials[{name}]", "score": values[name]["score"]}]}
elif operation == "step":
    n = (inputs.get("prev") or {}).get("n", 0) + 1
    assert n == inputs["round"]
    output = {"n": n, "go": n < scenario["threshold"]}
elif operation == "work":
    failed = scenario["fail"]
    output = {"score": 7}
elif operation in {"cleanup", "clean_inner", "clean_outer", "diagnose_inner", "diagnose_outer"}:
    assert "outcome" in inputs
    output = {"observed": True}
elif operation == "probe":
    output = {"ok": scenario["ok"]}
elif operation in {"yes", "no"}:
    output = {"branch": operation}
elif operation == "finish":
    output = {"seen": sorted(name for name in inputs if name in {"yes", "no"})}
else:
    raise ValueError(f"unknown operation {operation}")
print(json.dumps(output))
sys.exit(1 if failed else 0)
