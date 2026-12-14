# A search loop, a mapped two-task body, and a submit/wait pair with cleanup and diagnosis.

setup = task.Command(
    name = "setup",
    run = "./task.sh setup",
    emits = {"configs": "list"},
)

step = task.Command(
    name = "step",
    run = "./task.sh step",
    emits = {"n": "integer", "go": "boolean"},
)

search = task.Block(
    name = "search",
    depends_on = [setup],
    tasks = [step],
    result = step,
    loop = task.Loop(again = step.go, rounds = 5),
)

build = task.Command(name = "build", run = "./task.sh build")

score = task.Command(
    name = "score",
    run = "./task.sh score",
    depends_on = [build],
    emits = {"config": "string", "score": "integer"},
)

trials = task.Block(
    name = "trials",
    depends_on = [search],
    over = setup.configs.each(max = 4),
    tasks = [build, score],
    result = score,
)

pick = task.Command(
    name = "pick",
    run = "./task.sh pick",
    depends_on = [trials],
    emits = {"best": "string"},
)

submit = task.Command(
    name = "submit",
    run = "./task.sh submit",
    emits = {"job": "string"},
)

wait = task.Command(
    name = "wait",
    run = "./task.sh wait",
    depends_on = [submit],
    emits = {"state": ["done", "failed"]},
)

diagnose = task.Command(name = "diagnose", run = "./task.sh diagnose")

cleanup = task.Command(name = "cleanup", run = "./task.sh cleanup")

ship = task.Block(
    name = "ship",
    depends_on = [pick],
    tasks = [submit, wait],
    catch = [diagnose],
    ensure = [cleanup],
)

workflow.Playbook(tasks = [setup, search, trials, pick, ship])
