plan = task.Command(
    name = "plan",
    run = "./plan.sh",
    emits = {
        "model": "string",
        "gpus": "integer",
        "hours": "number",
        "est_usd": "number",
        "nodes": "list",
    },
    emits_files = ["out/cost.html", "out/nodes.csv", "out/plan.md"],
)

lint = task.Command(name = "lint", run = "./act.sh lint", depends_on = [plan])

gate = task.Route(
    name = "gate",
    decider = route.Human(review = "reviews/gate.md.j2", timeout = "20m"),
    questions = {
        "launch": route.Choice(
            ask = "Launch the training job?",
            options = {
                "approve": "start it on the cluster",
                "deny": "shelve the plan",
            },
        ),
        "nodes": route.Pick(
            ask = "Which nodes should run it?",
            source = plan.nodes,
            multiple = True,
        ),
        "checks": route.Choice(
            ask = "Which checks run alongside it?",
            options = {
                "smoke": "a one-step smoke run",
                "eval": "the held-out eval",
            },
            multiple = True,
            drop = ["uncertain"],
        ),
    },
)

launch = task.Command(
    name = "launch",
    run = "./act.sh launch",
    when = gate.launch.any_of("approve"),
    over = gate.nodes.each(max = 8),
)

smoke = task.Command(
    name = "smoke",
    run = "./act.sh smoke",
    when = gate.checks.any_of("smoke"),
)

held_out = task.Command(
    name = "eval",
    run = "./act.sh eval",
    when = gate.checks.any_of("eval"),
)

shelve = task.Command(
    name = "shelve",
    run = "./act.sh shelve",
    when = gate.launch.otherwise(),
)

done = task.Command(
    name = "done",
    run = "./act.sh done",
    depends_on = [launch, smoke, held_out, shelve, lint],
    join = "passed",
)

workflow.Playbook(
    tasks = [plan, lint, gate, launch, smoke, held_out, shelve, done],
    result = done,
)
