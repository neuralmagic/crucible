# One review round: a coder, two isolated reviewers, a policy gate, and the functional check.

candidate = agent(name = "implement", prompt = "Implement is_prime correctly.", session = "solver")

reviewers = [
    agent(
        name = "review-correctness",
        prompt = prompt_file("prompts/correctness.md"),
        model = "claude-opus-4-6",
        effort = "high",
        isolated = True,
        depends_on = [candidate],
    ),
    agent(
        name = "review-copy",
        prompt = prompt_file("prompts/copy.md"),
        model = "claude-sonnet-5",
        required = False,
        isolated = True,
        depends_on = [candidate],
    ),
]

gate = command(
    name = "gate",
    run = "./join_gate.sh",
    depends_on = reviewers,
    join = "passed",
)

score = evaluate(
    name = "measure",
    run = "./verify.sh",
    depends_on = [gate],
    emits = ["score", "solved"],
)

workflow(
    type = "playbook",
    tasks = [candidate] + reviewers + [gate, score],
    result = score,
)
