#[cfg(test)]
mod tests {
    use serde_json::Value;
    use std::process::Command;

    fn run(source: &str) -> Vec<Value> {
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
"#).unwrap();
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
}
