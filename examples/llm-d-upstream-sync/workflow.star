params = {
    "repository": {
        "type": "string",
        "default": "all",
        "choices": [
            "all",
            "llm-d-router",
            "llm-d-batch-gateway",
            "llm-d-async",
            "llm-d-kv-cache",
            "kv-cache-evictor",
            "modelexpress",
            "praxis-ai-grid-operator",
        ],
        "doc": "repository set to sync; all means the seven nightly repositories",
    },
    "dry_run": {
        "type": "bool",
        "default": True,
        "doc": "sign and verify merges locally, but do not push or open pull requests",
    },
    "commit_name": {
        "type": "string",
        "default": "ODH Upstream Sync",
        "doc": "Git author name for signed sync commits",
    },
    "commit_email": {
        "type": "string",
        "default": "odh-upstream-sync@users.noreply.github.com",
        "doc": "Git author email for signed sync commits",
    },
    "assignee": {
        "type": "string",
        "default": "zdtsw",
        "doc": "GitHub login to assign to newly opened pull requests; empty skips assignment",
    },
}

prepare = command(
    name = "prepare",
    run = "python3 prepare.py",
    timeout = "30m",
    emits = {"repositories": "list", "pending": "list", "up_to_date": "list"},
    emits_files = ["PREPARED.json"],
)

resolve_merges = skill(
    name = "resolve-merges",
    skill = "skills/llm-d-upstream-sync",
    args = {"repository": param("repository"), "dry_run": param("dry_run")},
    depends_on = [prepare],
    timeout = "1h",
    emits = {
        "pending": "list",
        "up_to_date": "list",
        "failed": "list",
        "failures": "list",
    },
    emits_files = ["MERGE_REPORT.md", "MERGE_STATE.json"],
)

post_merges = command(
    name = "post-merges",
    run = "python3 post-merges.py",
    depends_on = [prepare, resolve_merges],
    timeout = "30m",
    emits = {
        "prs": "links",
        "published": "integer",
        "dry_run": "boolean",
        "failed": "list",
    },
)

publish_report = report(
    name = "publish-report",
    destination = {"kind": "slack"},
    template = "reports/slack.md.j2",
    required = True,
)

workflow(
    type = "playbook",
    tasks = [prepare, resolve_merges, post_merges, publish_report],
    result = post_merges,
)
