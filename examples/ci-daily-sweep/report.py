"""Assemble the sweep report and the combined patch from what the fix instances captured."""

import json
import os
from pathlib import Path

OUTCOMES = (
    "fixed",
    "reproduced_unfixed",
    "fix_proposed",
    "not_reproduced",
    "inconclusive",
)


def read_inputs():
    raw = os.environ.get("CRUCIBLE_INPUTS")
    if raw:
        return json.loads(raw)
    path = os.environ.get("CRUCIBLE_INPUTS_FILE")
    if path:
        with open(path, encoding="utf-8") as handle:
            return json.load(handle)
    return {}


def main():
    inputs = read_inputs()
    params = inputs.get("params", {})
    title = "%s/%s" % (
        str(params.get("org", "vllm")),
        str(params.get("pipeline", "ci")),
    )
    query = str(params.get("query", "")).strip()
    sweep = inputs.get("sweep") or {}
    folded = inputs.get("fix") or {}
    outputs = folded.get("outputs", {}) if isinstance(folded, dict) else {}
    swept = sweep.get("builds", []) if isinstance(sweep, dict) else []

    counts = {outcome: 0 for outcome in OUTCOMES}
    rows = []
    patches = []
    for item in sorted(outputs):
        entry = outputs.get(item) or {}
        outcome = str(entry.get("outcome", "inconclusive"))
        counts[outcome] = counts.get(outcome, 0) + 1
        summary = " ".join(str(entry.get("summary", "")).split())
        build_url = str(entry.get("build_url", ""))
        failed = entry.get("failed_jobs", 0)
        rows.append((item, outcome, failed, summary, build_url))
        patch = Path("inputs/fix[%s]/PATCH.diff" % item)
        if patch.exists():
            body = patch.read_text(encoding="utf-8", errors="replace").strip()
            if body:
                patches.append("# build %s\n\n%s\n" % (item, body))

    heading = "# CI sweep: %s" % title
    if query:
        heading += " (query `%s`)" % query
    lines = [heading, ""]
    lines.append(
        "- swept: %d, fixed: %d, reproduced but unfixed: %d, fix proposed: %d, "
        "not reproduced: %d, inconclusive: %d"
        % (
            len(swept),
            counts["fixed"],
            counts["reproduced_unfixed"],
            counts["fix_proposed"],
            counts["not_reproduced"],
            counts["inconclusive"],
        )
    )
    lines.append("")
    lines.append("| build | outcome | failed jobs | summary | link |")
    lines.append("| --- | --- | --- | --- | --- |")
    for item, outcome, failed, summary, build_url in rows:
        cell = summary.replace("|", "\\|")
        link = "[CI](%s)" % build_url if build_url else "-"
        lines.append(
            "| %s | %s | %s | %s | %s |"
            % (item, outcome, failed, cell or "-", link)
        )
    lines.append("")
    if not rows:
        lines.append("No failed builds were selected in this sweep.")
        lines.append("")
    Path("REPORT.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    Path("PATCHES.diff").write_text(
        "\n".join(patches) if patches else "# no patches\n", encoding="utf-8"
    )

    print(
        json.dumps(
            {
                "swept": len(swept),
                "fixed": counts["fixed"],
                "reproduced_unfixed": counts["reproduced_unfixed"],
                "fix_proposed": counts["fix_proposed"],
                "not_reproduced": counts["not_reproduced"],
                "inconclusive": counts["inconclusive"],
            }
        )
    )


if __name__ == "__main__":
    main()
