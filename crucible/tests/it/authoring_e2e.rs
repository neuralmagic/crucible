#[cfg(test)]
mod tests {
    use serde_json::Value;
    use std::process::Command;

    fn run(source: &str) -> Vec<Value> {
        run_with_agent(source, "true")
    }

    fn run_with_agent(source: &str, agent_command: &str) -> Vec<Value> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("crucible.toml"), r#"edition = 3
[repo]
path = "."
[workspace]
dir = "workspace"
setup_cmd = "mkdir -p workspace && git -C workspace init -q && git -C workspace -c user.email=c@l -c user.name=c -c commit.gpgsign=false commit -q --allow-empty -m baseline"
[agent]
backend = "command"
agent_cmd = "true"
[workflow]
type = "playbook"
file = "workflow.star"
"#.replace("agent_cmd = \"true\"", &format!("agent_cmd = {}", serde_json::to_string(agent_command).unwrap()))).unwrap();
        std::fs::write(dir.path().join("workflow.star"), source).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_crucible"))
            .args([
                "plan",
                "run",
                "--manifest",
                "crucible.toml",
                "--max-cost",
                "1",
                "--max-time",
                "1m",
            ])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::read_to_string(dir.path().join("state/session.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn status<'a>(events: &'a [Value], name: &str) -> &'a str {
        events
            .iter()
            .find(|event| event["kind"] == "task_result" && event["task"] == name)
            .unwrap_or_else(|| panic!("no result for {name}: {events:?}"))["status"]
            .as_str()
            .unwrap()
    }

    #[test]
    fn typed_parameters_inferred_tasks_and_compound_conditions_execute_together() {
        let events = run(
            r#"params = {"attempts": param.Int(default = 3, min = 1, max = 10)}
a = task.Command("a", run = "printf '%s' '{\"ready\":true}'", emits = {"ready": "boolean"})
b = task.Command("b", run = "printf '%s' '{\"ready\":false}'", emits = {"ready": "boolean"})
both = task.Command("both", run = "echo '{}'", when = condition.All(a.ready, b.ready))
either = task.Command("either", run = "echo '{}'", when = condition.Any(a.ready, b.ready))
end = task.Command("end", run = "echo '{}'", depends_on = [both.optional(), either.optional()])
workflow.Playbook(result = end)
"#,
        );
        assert_eq!(status(&events, "both"), "not_taken");
        assert_eq!(status(&events, "either"), "pass");
        assert_eq!(status(&events, "end"), "pass");
        let plan = events
            .iter()
            .find(|event| event["kind"] == "plan_admitted")
            .unwrap();
        let either = plan["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["name"] == "either")
            .unwrap();
        assert_eq!(
            either["when_sources"],
            serde_json::json!(["a-ready", "b-ready"])
        );
        assert!(either["when"].as_str().unwrap().starts_with("any("));
    }

    #[test]
    fn compound_any_does_not_bypass_the_dependency_join() {
        let events = run(
            r#"a = task.Command("a", run = "printf '%s' '{\"ready\":true}'", emits = {"ready": "boolean"})
b = task.Command("b", run = "exit 1", required = False, emits = {"ready": "boolean"})
strict = task.Command("strict", run = "echo '{}'", required = False, when = condition.Any(a.ready, b.ready))
passing = task.Command("passing", run = "echo '{}'", join = "passed", when = condition.Any(a.ready, b.ready))
end = task.Command("end", run = "echo '{}'", depends_on = [strict, passing], join = "settled")
workflow.Playbook(result = end)
"#,
        );
        assert_eq!(status(&events, "strict"), "blocked");
        assert_eq!(status(&events, "passing"), "pass");
        assert_eq!(status(&events, "end"), "pass");
    }

    #[test]
    fn mapped_blocks_evaluate_compound_field_conditions_per_instance() {
        let events = run(
            r#"a = task.Command("a", run = "printf '%s' '{\"ready\":true}'", emits = {"ready": "boolean"})
b = task.Command("b", run = "printf '%s' '{\"ready\":false}'", emits = {"ready": "boolean"})
work = task.Command("work", run = "echo '{}'", when = condition.Any(a.ready, b.ready))
block = task.Block("block", tasks = [a, b, work], over = task.Repeat(times = 2))
workflow.Playbook(result = block)
"#,
        );
        let work: Vec<_> = events
            .iter()
            .filter(|event| {
                event["kind"] == "task_result"
                    && event["task"]
                        .as_str()
                        .is_some_and(|name| name.ends_with("/work"))
            })
            .collect();
        assert_eq!(work.len(), 2, "{events:?}");
        assert!(work.iter().all(|event| event["status"] == "pass"));
    }
    #[test]
    fn aligned_conditions_combine_instance_outputs_with_static_sources() {
        let events = run(
            r#"scan = task.Command("scan", run = "echo '{\"items\":[\"one\",\"two\"]}'", emits = {"items": "list"})
a = task.Command("a", run = "python3 -c 'import json, os; i = json.load(open(os.environ[\"CRUCIBLE_INPUTS_FILE\"])); print(json.dumps({\"ready\": i[\"item\"] == \"one\"}))'", emits = {"ready": "boolean"}, over = scan.items.each(max = 2))
b = task.Command("b", run = "echo '{\"ready\":true}'", emits = {"ready": "boolean"})
work = task.Command("work", run = "echo '{}'", over = scan.items.each(max = 2), when = condition.All(a.ready, b.ready))
root = task.Block("root", tasks = [scan, a, b, work])
workflow.Playbook(result = root)
"#,
        );
        assert_eq!(status(&events, "root/work[one]"), "pass");
        assert_eq!(status(&events, "root/work[two]"), "not_taken");
    }
    #[test]
    fn named_inputs_infer_dependencies_and_exclude_unselected_fields() {
        let events = run(r#"
scan = task.Command("scan", run = "echo '{\"findings\":[\"one\"],\"debug\":\"private\"}'", emits = {"findings": "list", "debug": "string"})
review = task.Command("review", inputs = {"issues": scan.findings}, run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); i=json.loads((p/"index.json").read_text()); e=next(e for e in i["entries"] if e["name"]=="issues"); assert e["producer"]=="scan"; assert e["declared_type"]=="list"; assert json.loads((p/e["path"]).read_text())==["one"]; assert "CRUCIBLE_INPUTS" not in os.environ; assert "CRUCIBLE_INPUTS_FILE" not in os.environ; assert "private" not in "".join(f.read_text() for f in p.rglob("*.json")); print("{}")'""")
workflow.Playbook(result = review)
"#);
        assert_eq!(status(&events, "review"), "pass");
        let admitted = events
            .iter()
            .find(|e| e["kind"] == "plan_admitted")
            .unwrap();
        assert_eq!(admitted["plan_version"], 2);
    }

    #[test]
    fn named_route_answers_preserve_decisions_and_mapped_keys() {
        let events = run(r#"
seed = task.Command("seed", run = "echo '{\"ready\":true,\"items\":[\"a\",\"b\"]}'", emits = {"ready":"boolean", "items":"list"})
gate = task.Route("gate", decider = route.Output(seed), questions = {"ready": route.Noul(ask = "Ready?")})
classify = task.Command("classify", over = seed.items.each(max = 2), run = "echo '{\"ready\":true}'", emits = {"ready":"boolean"})
mapped = task.Route("mapped", decider = route.Output(classify), over = seed.items.each(max = 2), questions = {"ready": route.Noul(ask = "Ready?")})
read = task.Command("read", inputs = {"answer":gate.ready, "answers":mapped.ready}, run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); entries=json.loads((p/"index.json").read_text())["entries"]; single=[e for e in entries if e["name"]=="answer"]; mapped=[e for e in entries if e["name"]=="answers"]; assert len(single)==1 and single[0]["key"] is None; assert [e["key"] for e in mapped]==["a","b"]; assert all(e["declared_type"]=="object" and e["status"]=="pass" for e in single+mapped); values=[json.loads((p/e["path"]).read_text()) for e in single+mapped]; assert all(v["label"]=="yes" and v["confidence"]==1 and v["probabilities"]=={"yes":1} for v in values); assert "CRUCIBLE_INPUTS_FILE" not in os.environ; print("{}")'""")
workflow.Playbook(result = read)
"#);
        assert_eq!(status(&events, "read"), "pass");
    }

    #[test]
    fn explicit_empty_inputs_keep_reserved_values_and_legacy_consumers_keep_whole_outputs() {
        let events = run(r#"
params = {"count": param.Int(default = 7)}
scan = task.Command("scan", run = "echo '{\"secret\":9}'", emits = {"secret": "integer"})
empty = task.Command("empty", depends_on = [scan], inputs = {}, run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); i=json.loads((p/"index.json").read_text()); assert [e["name"] for e in i["entries"]]==["params"]; print("{}")'""")
legacy = task.Command("legacy", depends_on = [scan, empty], run = """python3 -c 'import json,os; assert json.loads(os.environ["CRUCIBLE_INPUTS"])["scan"]["secret"]==9; assert "CRUCIBLE_INPUTS_DIR" not in os.environ; print("{}")'""")
workflow.Playbook(result = legacy)
"#);
        assert_eq!(status(&events, "empty"), "pass");
        assert_eq!(status(&events, "legacy"), "pass");
    }

    #[test]
    fn named_inputs_preserve_mapped_keys_and_settled_failure_status() {
        let events = run(r#"
scan = task.Command("scan", over = task.Each(["a", "b"], max = 2), run = "echo '{\"value\":42}'", emits = {"value": "integer"})
failed = task.Command("failed", run = "echo '{\"value\":\"unvalidated\"}'; exit 1", emits = {"value": "integer"}, required = False)
review = task.Command("review", inputs = {"items": scan.value, "failed": failed.value}, join = "settled", run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); i=json.loads((p/"index.json").read_text()); xs=[e for e in i["entries"] if e["name"]=="items"]; assert [e["key"] for e in xs]==["a","b"]; assert all(json.loads((p/e["path"]).read_text())==42 for e in xs); f=next(e for e in i["entries"] if e["name"]=="failed"); assert f["status"]=="fail"; assert json.loads((p/f["path"]).read_text())=="unvalidated"; print("{}")'""")
workflow.Playbook(result = review)
"#);
        assert_eq!(status(&events, "review"), "pass");
    }
    #[test]
    fn named_agent_inputs_use_bounded_prompts_and_the_same_file_contract() {
        let source = r#"
scan = task.Command("scan", run = "echo '{\"value\":42,\"debug\":\"DO_NOT_DELIVER\"}'", emits = {"value": "integer", "debug": "string"})
review = task.Agent("review", inputs = {"answer": scan.value}, prompt = "Review the answer input.")
workflow.Playbook(result = review)
"#;
        let agent = r#"python3 -c 'import os,json,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); assert p.is_absolute(); pathlib.Path("sub").mkdir(); os.chdir("sub"); i=json.loads((p/"index.json").read_text()); assert [e["name"] for e in i["entries"]]==["answer"]; assert json.loads((p/i["entries"][0]["path"]).read_text())==42; assert "CRUCIBLE_INPUTS" not in os.environ; assert "DO_NOT_DELIVER" not in os.environ["CRUCIBLE_PROMPT"]; pathlib.Path("../PLAN_TASK_RESULT.json").write_text("{}")'"#;
        let events = run_with_agent(source, agent);
        assert_eq!(status(&events, "review"), "pass");
    }
    #[test]
    fn aligned_named_inputs_keep_the_matching_key_and_static_values() {
        let events = run(r#"
seed = task.Command("seed", run = "echo '{\"items\":[\"a\",\"b\"]}'", emits = {"items":"list"})
items = seed.items.each(max = 2)
scan = task.Command("scan", over = items, run = """python3 -c 'import os,json; print(json.dumps({"value":json.loads(os.environ["CRUCIBLE_INPUTS"])["item"]}))'""", emits = {"value": "string"})
static = task.Command("static", run = "echo '{\"value\":7}'", emits = {"value": "integer"})
review = task.Command("review", over = items, inputs = {"own": scan.value, "shared": static.value}, run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); i=json.loads((p/"index.json").read_text()); own=[e for e in i["entries"] if e["name"]=="own"]; assert len(own)==1; e=own[0]; item=next(e for e in i["entries"] if e["name"]=="item"); expected=json.loads((p/item["path"]).read_text()); assert e["key"]==expected; assert json.loads((p/e["path"]).read_text())==expected; s=next(e for e in i["entries"] if e["name"]=="shared"); assert s["key"] is None; assert json.loads((p/s["path"]).read_text())==7; print("{}")'""")
workflow.Playbook(result = review)
"#);
        assert_eq!(status(&events, "review[a]"), "pass");
        assert_eq!(status(&events, "review[b]"), "pass");
    }

    #[test]
    fn oversized_named_producer_fields_fail_without_forwarding_the_value() {
        let events = run_with_agent(
            r#"
producer = task.Agent("producer", prompt = "Produce a large value.", emits = {"blob": "string"}, required = False)
review = task.Command("review", inputs = {"blob": producer.blob}, join = "settled", run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); i=json.loads((p/"index.json").read_text()); e=next(e for e in i["entries"] if e["name"]=="blob"); assert e["status"]=="fail"; assert not e["value_present"]; print("{}")'""")
workflow.Playbook(result = review)
"#,
            r#"python3 -c 'import json,pathlib; pathlib.Path("PLAN_TASK_RESULT.json").write_text(json.dumps({"blob":"x"*1048577}))'"#,
        );
        assert_eq!(status(&events, "producer"), "fail");
        assert_eq!(status(&events, "review"), "pass");
    }
    #[test]
    #[ignore = "requires a running Podman service and alpine:3"]
    fn podman_named_inputs_are_mounted_read_only_without_legacy_environment() {
        let events = run(r#"
scan = task.Command("scan", run = "echo '{\"value\":42}'", emits = {"value": "integer"})
review = task.Command("review", image = "docker.io/library/alpine:3", inputs = {"answer": scan.value}, run = """test -z "${CRUCIBLE_INPUTS+x}" && test -z "${CRUCIBLE_INPUTS_FILE+x}" && test "$(cat "$CRUCIBLE_INPUTS_DIR/values/0.json")" = 42 && ! touch "$CRUCIBLE_INPUTS_DIR/probe" && echo '{}'""")
workflow.Playbook(result = review)
"#);
        assert_eq!(status(&events, "review"), "pass");
    }
    #[test]
    fn named_loop_inputs_keep_round_and_previous_outputs() {
        let events = run(r#"
step = task.Command("step", inputs = {}, emits = {"go":"boolean"}, run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); i=json.loads((p/"index.json").read_text()); v={e["name"]:json.loads((p/e["path"]).read_text()) for e in i["entries"]}; r=v["round"]; assert r==1 or v["prev"]; print(json.dumps({"go":r<2}))'""")
root = task.Block("root", tasks = [step], result = step, loop = task.Loop(again = step.go, rounds = 3))
workflow.Playbook(result = root)
"#);
        assert_eq!(status(&events, "root"), "pass");
        assert!(events.iter().any(|e| {
            e["kind"] == "task_result"
                && e["task"]
                    .as_str()
                    .is_some_and(|s| s.contains("[round-2]/step"))
                && e["status"] == "pass"
        }));
    }

    #[test]
    fn aligned_inputs_inside_mapped_blocks_keep_the_outer_instance_key() {
        let events = run(r#"
seed = task.Command("seed", run = "echo '{\"items\":[\"a\",\"b\"]}'", emits = {"items":"list"})
scan = task.Command("scan", over = seed.items.each(max = 2), run = """python3 -c 'import json,os; print(json.dumps({"value":json.loads(os.environ["CRUCIBLE_INPUTS"])["item"]}))'""", emits = {"value":"string"})
read = task.Command("read", inputs = {"own":scan.value}, run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); i=json.loads((p/"index.json").read_text()); own=[e for e in i["entries"] if e["name"]=="own"]; assert len(own)==1; e=own[0]; assert e["key"] in ["a","b"]; assert json.loads((p/e["path"]).read_text())==e["key"]; print("{}")'""")
root = task.Block("root", tasks = [read], depends_on = [scan], over = seed.items.each(max = 2))
workflow.Playbook(result = root)
"#);
        assert_eq!(status(&events, "root[a]/read"), "pass");
        assert_eq!(status(&events, "root[b]/read"), "pass");
    }

    #[test]
    fn skipped_maps_are_not_empty_folds_and_passed_joins_ignore_failed_keyed_values() {
        let events = run(r#"
seed = task.Command("seed", run = "echo '{\"items\":[\"a\"],\"ready\":false}'", emits = {"items":"list", "ready":"boolean"})
skipped = task.Command("skipped", over = seed.items.each(max = 1), when = seed.ready, run = "echo '{\"value\":1}'", emits = {"value":"integer"}, required = False)
empty = task.Command("empty", over = task.Each([], max = 1), run = "echo '{\"value\":1}'", emits = {"value":"integer"})
failed = task.Command("failed", run = "echo '{}'; exit 1", emits = {"notes":"object"}, required = False)
read = task.Command("read", inputs = {"skip":skipped.value,"empty":empty.value}, join = "settled", run = """python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["CRUCIBLE_INPUTS_DIR"]); i=json.loads((p/"index.json").read_text()); s=next(e for e in i["entries"] if e["name"]=="skip"); e=next(e for e in i["entries"] if e["name"]=="empty"); assert s["status"]=="not_taken" and not s["empty_fold"]; assert e["empty_fold"]; print("{}")'""")
passed = task.Command("passed", depends_on = [read, failed], inputs = {"notes":failed.notes}, keyed = [failed.notes], join = "passed", over = seed.items.each(max = 1), run = "echo '{}'")
workflow.Playbook(result = passed)
"#);
        assert_eq!(status(&events, "read"), "pass");
        assert_eq!(status(&events, "passed[a]"), "pass");
    }
}
