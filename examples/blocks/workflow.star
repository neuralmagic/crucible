# A search loop, a mapped two-task body, and a submit/wait pair with cleanup and diagnosis.

setup = command(
    name = "setup",
    run = "./task.sh setup",
    emits = {"configs": "list"},
)

step = command(
    name = "step",
    run = "./task.sh step",
    emits = {"n": "integer", "go": "boolean"},
)

search = block(
    name = "search",
    depends_on = [setup],
    tasks = [step],
    result = step,
    loop = loop(again = step.go, rounds = 5),
)

build = command(name = "build", run = "./task.sh build", retry = 1)

score = command(
    name = "score",
    run = "./task.sh score",
    depends_on = [build],
    emits = {"config": "string", "score": "integer"},
)

trials = block(
    name = "trials",
    depends_on = [search],
    over = each(setup.configs, max = 4),
    tasks = [build, score],
    result = score,
)

pick = command(
    name = "pick",
    run = "./task.sh pick",
    depends_on = [trials],
    emits = {"best": "string"},
)

submit = command(
    name = "submit",
    run = "./task.sh submit",
    retry = 2,
    emits = {"job": "string"},
)

wait = command(
    name = "wait",
    run = "./task.sh wait",
    depends_on = [submit],
    emits = {"state": ["done", "failed"]},
)

diagnose = command(name = "diagnose", run = "./task.sh diagnose")

cleanup = command(name = "cleanup", run = "./task.sh cleanup")

ship = block(
    name = "ship",
    depends_on = [pick],
    tasks = [submit, wait],
    catch = [diagnose],
    ensure = [cleanup],
)

workflow(type = "playbook", tasks = [setup, search, trials, pick, ship])
