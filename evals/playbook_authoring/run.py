import argparse
import copy
import hashlib
import json
import math
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from cases import CASES, evaluate

HERE = Path(__file__).resolve().parent
MANIFEST = '''edition = 2
[workspace]
inject = ["tasks.py", "scenario.json"]
[agent]
backend = "command"
agent_cmd = "true"
goal = "Run the authoring evaluation"
[workflow]
type = "playbook"
[[workflow.task]]
name = "placeholder"
kind = "command"
command = "true"
'''

COMMON = """A playbook is a static graph of named tasks. A block contains task, catch, and ensure lists.
Names are unique within their scope. Dependencies name tasks in the same list or declared dependencies inherited from an enclosing block.
A parent sees only a block's result or exports, not private children. Exports must reference typed fields of unmapped direct body tasks.
Tasks are required by default. Failed required body tasks fail the block; catch diagnoses without recovering failure; ensure always cleans up.
A loop's result from the preceding round is available as prev and the current round number as round. A mapped frame has item.
The launcher supplies cost, wall-clock, and dispatch ceilings; do not declare workflow-wide cost/time limits.
Use exactly the requested task names and frozen commands. Do not write scripts, inline shell, agent tasks, reports, or extra operations.
Only command and block tasks are needed. Commands receive JSON inputs in CRUCIBLE_INPUTS; their implementations are supplied.
"""

REFERENCES = {
    "dsl": '''Write Starlark source, ending with workflow(type="playbook", tasks=[root_tasks]).
command(name="read", run="python3 tasks.py read", emits={"score":"number"}, depends_on=[upstream], required=True, join="all") returns a task value.
Omit unused arguments. Types include string, integer, number, boolean, list, object.
block(name="group", tasks=[body_tasks], catch=[handler_tasks], ensure=[cleanup_tasks], result=body_task) returns a block task value.
Alternatively exports={"score":body_task.score} selects typed fields. Do not supply result and exports together.
over=producer.items and max_fanout=4 map a task or block; list literals are also accepted. Declare depends_on=[producer] as needed.
loop(again=step.go, rounds=4) defines repetition; pass it to block(..., loop=loop(...)).
when=probe.ok requires a boolean field to be true; when=probe.ok.any_of(False) requires false. Declare depends_on=[probe].
join="passed" on a consumer lets it run after at least one dependency passes; only passing outputs become inputs.
Nested tasks are placed only in their owning block; workflow(tasks=...) lists root tasks only.
Example: a=command(name="a",run="python3 tasks.py a",emits={"score":"number"})
b=block(name="b",tasks=[a],exports={"score":a.score})
workflow(type="playbook",tasks=[b])
''',
    "json": '''Write a JSON workflow object {"type":"playbook","task":[root_tasks]}.
A command is {"name":"read","kind":"command","command":"python3 tasks.py read","emits":{"score":"number"},"depends_on":["upstream"],"required":true,"join":"all"}.
Omit unused fields. Types include string, integer, number, boolean, list, object.
A block is {"name":"group","kind":"block","task":[body_tasks],"catch":[handler_tasks],"ensure":[cleanup_tasks],"result":"body_task"}.
Alternatively "exports":{"score":{"task":"body_task","field":"score"}} selects typed fields. Do not supply result and exports together.
"over":{"task":"producer","field":"items"} and "max_fanout":4 map a task or block; an array of strings is also accepted. Declare "depends_on":["producer"] as needed.
"loop":{"again":{"task":"step","field":"go"},"rounds":4} defines repetition on a block.
"when":{"task":"probe","field":"ok"} requires a boolean field to be true; add "is":[false] to require false. Declare "depends_on":["probe"].
"join":"passed" on a consumer lets it run after at least one dependency passes; only passing outputs become inputs.
Nested tasks are placed only in their owning block; the root task array lists root tasks only.
Example: {"type":"playbook","task":[{"name":"b","kind":"block","task":[{"name":"a","kind":"command","command":"python3 tasks.py a","emits":{"score":"number"}}],"exports":{"score":{"task":"a","field":"score"}}}]}
''',
}


def invoke(binary, cwd, *args):
    return subprocess.run([str(binary), *args], cwd=cwd, text=True, capture_output=True, timeout=60)


def task_tree(tasks):
    for task in tasks:
        yield task
        if task.get("kind") == "block":
            for section in ["task", "catch", "ensure"]:
                yield from task_tree(task.get(section, []))


def assess(binary, case, form, source, directory):
    directory.mkdir(parents=True, exist_ok=True)
    file = directory / ("workflow.star" if form == "dsl" else "workflow.json")
    file.write_text(source)
    (directory / "crucible.toml").write_text(MANIFEST)
    (directory / "scenario.json").write_text(json.dumps(case.scenarios[0]))
    shutil.copy(HERE / "tasks.py", directory / "tasks.py")
    started = time.monotonic()
    result = {"valid": False, "correct": False, "checks": {}, "diagnostics": ""}
    compiled = invoke(binary, directory, "plan", "compile-workflow", "--file", file.name, "--manifest", "crucible.toml")
    if compiled.returncode:
        result["diagnostics"] = compiled.stderr[-6000:]
        result["validation_seconds"] = time.monotonic() - started
        return result
    graph = json.loads(compiled.stdout)
    result["valid"] = True
    result["validation_seconds"] = time.monotonic() - started
    (directory / "compiled.json").write_text(json.dumps(graph, indent=2))
    permitted = {f"python3 tasks.py {operation}" for operation in case.operations}
    for task in task_tree(graph["task"]):
        output_route = task["kind"] == "route" and task.get("decider", {}).get("kind") == "output"
        if (task["kind"] not in {"command", "block"} and not output_route) or (task["kind"] == "command" and task["command"] not in permitted):
            result["diagnostics"] = "Only the requested frozen commands and command/block task kinds may execute."
            return result
    for index, scenario in enumerate(case.scenarios):
        run = directory / f"scenario-{index}"
        run.mkdir(exist_ok=True)
        shutil.copy(directory / "crucible.toml", run / "crucible.toml")
        shutil.copy(HERE / "tasks.py", run / "tasks.py")
        (run / "scenario.json").write_text(json.dumps(scenario))
        executed = invoke(binary, run, "plan", "run", "--manifest", "crucible.toml", "--max-cost", "1", "--max-time", "15s", "--max-dispatches", "40")
        (run / "stdout.txt").write_text(executed.stdout)
        (run / "stderr.txt").write_text(executed.stderr)
        log = run / "state" / "session.jsonl"
        events = [json.loads(line) for line in log.read_text().splitlines() if line.strip()] if log.exists() else []
        checks = evaluate(case, scenario, graph, events, executed.returncode)
        result["checks"].update({f"scenario_{index}/{name}": value for name, value in checks.items()})
        if executed.returncode not in {0, 3}:
            result["diagnostics"] += executed.stderr[-2000:]
    result["correct"] = bool(result["checks"]) and all(result["checks"].values())
    if not result["correct"]:
        result["diagnostics"] += "\nUnmet requirements: " + ", ".join(name for name, passed in result["checks"].items() if not passed)
    return result


def author(model, prompt, cwd, conversation=None):
    schema = {"type": "object", "properties": {"source": {"type": "string"}}, "required": ["source"], "additionalProperties": False}
    settings = {"permissions": {"deny": ["command(*)", "read_file(*)", "write_file(*)", "edit_file(*)"]}}
    command = ["agy", "--model", model, "--effort", "high", "--mode", "plan", "--disable-slash-commands", "--settings", json.dumps(settings),
               "--output-format", "stream-json", "--json-schema", json.dumps(schema), "--print-timeout", "240s", "--print", prompt]
    if conversation:
        command += ["--conversation", conversation]
    started = time.monotonic()
    output = subprocess.run(command, cwd=cwd, text=True, capture_output=True, timeout=270)
    elapsed = time.monotonic() - started
    result = None
    for line in output.stdout.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if event.get("event") == "result":
            result = event.get("result")
    if result is None:
        raise RuntimeError(f"agy returned no result (exit {output.returncode}): {output.stderr[-2000:]}")
    response = result.get("response", "")
    if isinstance(response, dict):
        decoded = response
    else:
        response = response.strip()
        if response.startswith("```") and response.endswith("```"):
            response = response.split("\n", 1)[1].rsplit("```", 1)[0]
        try:
            decoded = json.loads(response)
        except json.JSONDecodeError:
            decoded = {"source": response}
    source = decoded.get("source", "") if isinstance(decoded, dict) else ""
    return source, result.get("conversation_id"), {"author_seconds": elapsed, "source_bytes": len(source.encode()), "usage": result.get("usage")}


def summarize(records):
    summary = {}
    for form in ["dsl", "json"]:
        rows = [row for row in records if row["format"] == form]
        if not rows:
            continue
        summary[form] = {
            "samples": len(rows),
            "first_pass_valid": sum(row["attempts"][0]["assessment"]["valid"] for row in rows),
            "first_pass_correct": sum(row["attempts"][0]["assessment"]["correct"] for row in rows),
            "final_correct": sum(row["attempts"][-1]["assessment"]["correct"] for row in rows),
            "repairs": sum(len(row["attempts"]) - 1 for row in rows),
            "author_seconds": round(sum(attempt["metrics"]["author_seconds"] for row in rows for attempt in row["attempts"]), 2),
            "source_bytes": sum(row["attempts"][-1]["metrics"]["source_bytes"] for row in rows),
        }
    pairs = {}
    for row in records:
        pairs.setdefault((row["case"], row["trial"]), {})[row["format"]] = row["attempts"][-1]["assessment"]["correct"]
    wins = sum(pair.get("json") is True and pair.get("dsl") is False for pair in pairs.values())
    losses = sum(pair.get("dsl") is True and pair.get("json") is False for pair in pairs.values())
    discordant = wins + losses
    p = min(1.0, 2 * sum(math.comb(discordant, k) for k in range(min(wins, losses) + 1)) / 2 ** discordant) if discordant else 1.0
    summary["paired_final_correctness"] = {"json_wins": wins, "dsl_wins": losses, "two_sided_exact_p": p}
    return summary


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--crucible", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--model", default="gemini-4-neon-high")
    parser.add_argument("--trials", type=int, default=2)
    parser.add_argument("--repairs", type=int, default=1)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.trials < 1 or args.repairs < 0:
        parser.error("trials must be positive and repairs must be nonnegative")
    if args.output.exists() and any(args.output.iterdir()):
        parser.error("use a new or empty output directory to keep runs independent")
    binary = args.crucible.resolve()
    args.output.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        for case in CASES:
            for form in ["dsl", "json"]:
                source = case.dsl if form == "dsl" else json.dumps(case.workflow, indent=2)
                result = assess(binary, case, form, source, args.output / case.name / form)
                print(json.dumps({"case": case.name, "format": form, **result}), flush=True)
                if not result["correct"]:
                    raise SystemExit("reference case failed")
            broken = copy.deepcopy(case.workflow)
            if case.name == "mapped_exports":
                broken["task"][2]["max_fanout"] = 3
            elif case.name == "nested_loop":
                broken["task"][0]["task"][0]["loop"]["rounds"] = 1
            elif case.name == "failure_cleanup":
                broken["task"][0]["task"][0]["catch"] = []
            else:
                broken["task"][3]["depends_on"] = ["yes"]
            result = assess(binary, case, "json", json.dumps(broken), args.output / case.name / "negative")
            if result["correct"]:
                raise SystemExit(f"oracle accepted incorrect {case.name}")
            print(json.dumps({"case": case.name, "negative_rejected": True}), flush=True)
        return
    frozen_binary = args.output / "crucible"
    shutil.copy2(binary, frozen_binary)
    binary = frozen_binary.resolve()
    records = []
    report = {"model": args.model, "effort": "high", "trials_per_case": args.trials, "repair_limit": args.repairs,
              "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(), "records": records}
    for trial in range(args.trials):
        for case_index, case in enumerate(CASES):
            forms = ["dsl", "json"] if (trial + case_index) % 2 == 0 else ["json", "dsl"]
            for form in forms:
                record = {"case": case.name, "trial": trial, "format": form, "attempts": []}
                conversation = None
                prompt = "Author the requested Crucible playbook. Do not use tools or inspect files. Return an object with a source string containing only the complete source.\n\n" + COMMON + "\nFORMAT REFERENCE\n" + REFERENCES[form] + "\nREQUEST\n" + case.request
                with tempfile.TemporaryDirectory(prefix="crucible-author-") as agent_dir:
                    for attempt in range(args.repairs + 1):
                        directory = args.output / f"{trial}-{case.name}-{form}" / str(attempt)
                        directory.mkdir(parents=True, exist_ok=True)
                        (directory / "prompt.txt").write_text(prompt)
                        source, conversation, metrics = author(args.model, prompt, agent_dir, conversation)
                        assessment = assess(binary, case, form, source, directory)
                        record["attempts"].append({"metrics": metrics, "assessment": assessment})
                        print(json.dumps({"case": case.name, "trial": trial, "format": form, "attempt": attempt, "valid": assessment["valid"], "correct": assessment["correct"]}), flush=True)
                        if assessment["correct"]:
                            break
                        prompt = "Repair the same playbook, preserving every original requirement. Return the full corrected source in the same source field. Do not use tools.\n\n" + assessment["diagnostics"][:6000]
                records.append(record)
                report["summary"] = summarize(records)
                (args.output / "report.json").write_text(json.dumps(report, indent=2))
    print(json.dumps(report["summary"], indent=2), flush=True)


if __name__ == "__main__":
    main()
