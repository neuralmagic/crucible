# The smallest autoresearch loop: propose a change, measure it, go again until the measure stops it.

propose = task.Command(name = "propose", run = "./bump.sh")

measure = task.Evaluate(
    name = "measure",
    run = "./measure.sh",
    depends_on = [propose],
    emits = {"score": "integer", "more": "boolean"},
)

climb = task.Block(
    name = "climb",
    tasks = [propose, measure],
    result = measure,
    loop = task.Loop(again = measure.more, rounds = 8),
)

workflow.Playbook([climb], result = climb)
