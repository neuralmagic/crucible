from dataclasses import dataclass


@dataclass(frozen=True)
class Case:
    name: str
    request: str
    scenarios: tuple[dict, ...]
    operations: tuple[str, ...]
    dsl: str
    workflow: dict


def command(name, operation=None, **fields):
    return {"name": name, "kind": "command", "command": f"python3 tasks.py {operation or name}", **fields}


def block(name, tasks, **fields):
    return {"name": name, "kind": "block", "task": tasks, **fields}


def workflow(*tasks):
    return {"type": "playbook", "task": list(tasks)}


CASES = (
    Case(
        "mapped_exports",
        "Create root commands discover (emits variants:list) and baseline (emits base:number). "
        "Create a block trials mapped over discover.variants, capped at 4 items, depending on discover and baseline. "
        "Its body has score (emits score:number, depends on inherited baseline) and label (emits variant:string). "
        "Export score.score as score and label.variant as variant. Root command best depends on trials and uses the frozen best operation to select the highest score. "
        "Use the named frozen operation for each command. Discovery varies between runs; do not hardcode the mapped items.",
        ({"variants": ["small", "large"], "base": 4}, {"variants": ["large", "tiny"], "base": 10}),
        ("discover", "baseline", "score", "label", "best"),
        '''discover = command(name="discover", run="python3 tasks.py discover", emits={"variants":"list"})
baseline = command(name="baseline", run="python3 tasks.py baseline", emits={"base":"number"})
score = command(name="score", run="python3 tasks.py score", depends_on=[baseline], emits={"score":"number"})
label = command(name="label", run="python3 tasks.py label", emits={"variant":"string"})
trials = block(name="trials", tasks=[score,label], depends_on=[discover,baseline], over=discover.variants, max_fanout=4, exports={"score":score.score,"variant":label.variant})
best = command(name="best", run="python3 tasks.py best", depends_on=[trials])
workflow(type="playbook", tasks=[discover,baseline,trials,best])
''',
        workflow(
            command("discover", emits={"variants": "list"}), command("baseline", emits={"base": "number"}),
            block("trials", [command("score", depends_on=["baseline"], emits={"score": "number"}), command("label", emits={"variant": "string"})],
                  depends_on=["discover", "baseline"], over={"task": "discover", "field": "variants"}, max_fanout=4,
                  exports={"score": {"task": "score", "field": "score"}, "variant": {"task": "label", "field": "variant"}}),
            command("best", depends_on=["trials"]),
        ),
    ),
    Case(
        "nested_loop",
        "Create a root block bundle. Its body contains a loop block search. search runs command step "
        "(emits n:integer and go:boolean), publishes step as its result, repeats while step.go, and has a maximum of 4 rounds. "
        "bundle exports search.n as n and has ensure command cleanup. Cleanup must run once after the whole search, not after each round. "
        "Use frozen operations step and cleanup. The step operation reads prev.n and round; its stopping threshold varies by run.",
        ({"threshold": 2}, {"threshold": 3}),
        ("step", "cleanup"),
        '''step = command(name="step", run="python3 tasks.py step", emits={"n":"integer","go":"boolean"})
search = block(name="search", tasks=[step], result=step, loop=loop(again=step.go, rounds=4))
cleanup = command(name="cleanup", run="python3 tasks.py cleanup")
bundle = block(name="bundle", tasks=[search], exports={"n":search.n}, ensure=[cleanup])
workflow(type="playbook", tasks=[bundle])
''',
        workflow(block("bundle", [block("search", [command("step", emits={"n": "integer", "go": "boolean"})],
                                        result="step", loop={"again": {"task": "step", "field": "go"}, "rounds": 4})],
                       exports={"n": {"task": "search", "field": "n"}}, ensure=[command("cleanup")])),
    ),
    Case(
        "failure_cleanup",
        "Create root block outer containing block inner. inner's body is required command work (emits score:number), "
        "and it exports work.score as score. inner has catch command diagnose_inner and ensure command clean_inner. "
        "outer has catch command diagnose_outer and ensure command clean_outer. Use the named frozen command operations. "
        "On work failure both catches must run, both ensure sections must run, and the run must remain failed. "
        "On work success neither catch runs, but both ensure sections still run. Do not make work or inner advisory.",
        ({"fail": True}, {"fail": False}),
        ("work", "diagnose_inner", "clean_inner", "diagnose_outer", "clean_outer"),
        '''work = command(name="work", run="python3 tasks.py work", emits={"score":"number"})
di = command(name="diagnose_inner", run="python3 tasks.py diagnose_inner")
ci = command(name="clean_inner", run="python3 tasks.py clean_inner")
inner = block(name="inner", tasks=[work], exports={"score":work.score}, catch=[di], ensure=[ci])
do = command(name="diagnose_outer", run="python3 tasks.py diagnose_outer")
co = command(name="clean_outer", run="python3 tasks.py clean_outer")
outer = block(name="outer", tasks=[inner], catch=[do], ensure=[co])
workflow(type="playbook", tasks=[outer])
''',
        workflow(block("outer", [block("inner", [command("work", emits={"score": "number"})],
                                       exports={"score": {"task": "work", "field": "score"}},
                                       catch=[command("diagnose_inner")], ensure=[command("clean_inner")])],
                       catch=[command("diagnose_outer")], ensure=[command("clean_outer")])),
    ),
    Case(
        "conditional_join",
        "Create root command probe (emits ok:boolean). Root commands yes and no depend on probe: yes runs only when probe.ok is true, "
        "no runs only when it is false. A root command finish depends on both branches with join=passed and runs after whichever branch passed. "
        "Use frozen operations probe, yes, no, and finish. Both branches remain required; the unselected branch must be not_taken. "
        "The probe result varies by run; do not hardcode which branch runs.",
        ({"ok": True}, {"ok": False}),
        ("probe", "yes", "no", "finish"),
        '''probe = command(name="probe", run="python3 tasks.py probe", emits={"ok":"boolean"})
yes = command(name="yes", run="python3 tasks.py yes", depends_on=[probe], when=probe.ok)
no = command(name="no", run="python3 tasks.py no", depends_on=[probe], when=probe.ok.any_of(False))
finish = command(name="finish", run="python3 tasks.py finish", depends_on=[yes,no], join="passed")
workflow(type="playbook", tasks=[probe,yes,no,finish])
''',
        workflow(command("probe", emits={"ok": "boolean"}),
                 command("yes", depends_on=["probe"], when={"task": "probe", "field": "ok"}),
                 command("no", depends_on=["probe"], when={"task": "probe", "field": "ok", "is": [False]}),
                 command("finish", depends_on=["yes", "no"], join="passed")),
    ),
)


def evaluate(case, scenario, graph, events, exit_code):
    checks = {}
    rows = {event["task"]: event for event in events if event.get("kind") == "task_result"}
    output = lambda name: rows.get(name, {}).get("output") or {}
    passed = lambda name: rows.get(name, {}).get("status") == "pass"
    root = {task["name"]: task for task in graph["task"]}
    checks["run_verdict"] = exit_code == (3 if scenario.get("fail") else 0)
    if case.name == "mapped_exports":
        trials = root.get("trials", {})
        checks["bounded_dynamic_mapping"] = trials.get("over") == {"task": "discover", "field": "variants"} and trials.get("max_fanout") == 4
        scores = {"tiny": 1, "small": 2, "large": 5}
        for item in scenario["variants"]:
            checks[f"export_{item}"] = output(f"trials[{item}]") == {"score": scenario["base"] + scores[item], "variant": item}
        checks["typed_export_contract"] = set(trials.get("exports", {})) == {"score", "variant"}
        kept = output("best").get("kept", [])
        best = max(scenario["variants"], key=lambda item: scores[item])
        checks["best_result"] = kept == [{"task": f"trials[{best}]", "score": scenario["base"] + scores[best]}]
    elif case.name == "nested_loop":
        bundle = root.get("bundle", {})
        search = next((task for task in bundle.get("task", []) if task["name"] == "search"), {})
        checks["loop_bound"] = search.get("loop", {}).get("rounds") == 4
        checks["previous_round_output"] = output("bundle") == {"n": scenario["threshold"]}
        checks["exact_rounds"] = len([name for name in rows if name.startswith("bundle/search[") and name.endswith("/step")]) == scenario["threshold"]
        checks["cleanup_once"] = sum(event.get("kind") == "task_result" and event.get("task") == "bundle/cleanup" for event in events) == 1 and passed("bundle/cleanup")
        checks["condition_stop"] = any(event.get("kind") == "loop_stopped" and event.get("task") == "bundle/search" and event.get("reason") == "condition" for event in events)
    elif case.name == "failure_cleanup":
        outer = root.get("outer", {})
        inner = next((task for task in outer.get("task", []) if task["name"] == "inner"), {})
        work = next((task for task in inner.get("task", []) if task["name"] == "work"), {})
        checks["required_failure_chain"] = bool(work) and all(task.get("required", True) for task in [outer, inner, work])
        for name in ["outer/inner/clean_inner", "outer/clean_outer"]:
            checks[name] = passed(name)
        for name in ["outer/inner/diagnose_inner", "outer/diagnose_outer"]:
            checks[name] = passed(name) if scenario["fail"] else name not in rows
        checks["unrecovered_failure"] = rows.get("outer", {}).get("status") == ("fail" if scenario["fail"] else "pass")
        order = [event.get("task") for event in events if event.get("kind") == "task_result"]
        relevant = ["outer/inner/work"]
        if scenario["fail"]:
            relevant += ["outer/inner/diagnose_inner"]
        relevant += ["outer/inner/clean_inner"]
        if scenario["fail"]:
            relevant += ["outer/diagnose_outer"]
        relevant += ["outer/clean_outer"]
        checks["handler_order"] = all(name in order for name in relevant) and [order.index(name) for name in relevant] == sorted(order.index(name) for name in relevant)
    elif case.name == "conditional_join":
        chosen, skipped = ("yes", "no") if scenario["ok"] else ("no", "yes")
        checks["chosen_branch"] = passed(chosen)
        checks["unselected_branch"] = rows.get(skipped, {}).get("status") == "not_taken"
        checks["rejoined_result"] = output("finish") == {"seen": [chosen]}
        checks["required_branches"] = all(root.get(name, {}).get("required", True) for name in ["yes", "no"])
        checks["passed_join"] = root.get("finish", {}).get("join") == "passed"
    return checks
