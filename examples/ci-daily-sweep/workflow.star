params = {
    "org": {
        "type": "string",
        "default": "vllm",
        "doc": "Buildkite organization, as it appears in buildkite.com/<org>/<pipeline>",
    },
    "pipeline": {
        "type": "string",
        "default": "ci",
        "doc": "Buildkite pipeline, as it appears in buildkite.com/<org>/<pipeline>",
    },
    "query": {
        "type": "string",
        "default": "nightly",
        "doc": "only builds whose message or branch contains this text; empty means all failed builds",
    },
    "days": {
        "type": "string",
        "default": "7",
        "doc": "how many days back the builds page is filtered",
    },
    "max_runs": {
        "type": "string",
        "default": "3",
        "doc": "newest N failed builds to handle per sweep, 1 to 6",
    },
    "since": {
        "type": "string",
        "default": "",
        "doc": "only builds created after this RFC 3339 timestamp; a schedule cursor fills it",
    },
    "repo": {
        "type": "string",
        "default": "vllm-project/vllm",
        "doc": "GitHub repository the pipeline builds, owner/name",
    },
}

sweep = command(
    name = "sweep",
    run = "python3 sweep.py",
    emits = {"builds": "list", "newest_created_at": "string"},
    timeout = "10m",
)

fix = skill(
    name = "fix",
    skill = "skills/fix-ci-failure",
    args = {"org": param("org"), "pipeline": param("pipeline"), "repo": param("repo")},
    over = each(sweep.builds, max = 6),
    isolated = True,
    required = False,
    timeout = "45m",
    emits = {
        "outcome": [
            "fixed",
            "reproduced_unfixed",
            "fix_proposed",
            "not_reproduced",
            "inconclusive",
        ],
        "summary": "string",
        "build_url": "string",
        "failed_jobs": "integer",
    },
    emits_files = ["REPORT.md", "PATCH.diff"],
)

report = command(
    name = "report",
    run = "python3 report.py",
    depends_on = [sweep, fix],
    join = "passed",
    emits = {
        "swept": "integer",
        "fixed": "integer",
        "reproduced_unfixed": "integer",
        "fix_proposed": "integer",
        "not_reproduced": "integer",
        "inconclusive": "integer",
    },
    emits_files = ["REPORT.md", "PATCHES.diff"],
    timeout = "10m",
)

workflow(type = "playbook", tasks = [sweep, fix, report], result = report)
