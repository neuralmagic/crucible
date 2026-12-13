read = task.Command(name = "read", run = "./read.sh", emits = ["ticket"])

gate = task.Route(
    name = "gate",
    depends_on = [read],
    decider = route.Model(min_confidence = 0.8),
    questions = {
        "bucket": route.Choice(
            ask = "Which queue owns this ticket?",
            options = {
                "outage": "the product is down or unusable",
                "billing": "charges, invoices, refunds",
                "feature": "a request for something new",
            },
        ),
        "urgent": route.Noul(
            ask = "Does the customer need a reply within the hour?",
            drop = ["no", "uncertain"],
        ),
    },
)

page = task.Command(name = "page", run = "./act.sh page", when = gate.urgent)

oncall = task.Command(name = "oncall", run = "./act.sh oncall", when = gate.bucket.any_of("outage"))

finance = task.Command(name = "finance", run = "./act.sh finance", when = gate.bucket.any_of("billing"))

backlog = task.Command(
    name = "backlog",
    run = "./act.sh backlog",
    when = gate.bucket.otherwise(),
)

filed = task.Command(
    name = "filed",
    run = "./act.sh filed",
    depends_on = [oncall, finance, backlog],
    join = "passed",
)

workflow.Playbook(tasks = [read, gate, page, oncall, finance, backlog, filed], result = filed)
