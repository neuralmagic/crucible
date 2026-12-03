"""List the newest failed Buildkite builds matching a query and emit their numbers."""

import json
import os
import re
import urllib.error
import urllib.parse
import urllib.request

SITE = "https://buildkite.com"
BUILD_ROW = re.compile(r'<article class="group/build-row.*?</article>', re.S)


def read_inputs():
    raw = os.environ.get("CRUCIBLE_INPUTS")
    if raw:
        return json.loads(raw)
    path = os.environ.get("CRUCIBLE_INPUTS_FILE")
    if path:
        with open(path, encoding="utf-8") as handle:
            return json.load(handle)
    return {}


def fetch(url):
    request = urllib.request.Request(
        url, headers={"User-Agent": "crucible-ci-sweep", "Accept": "*/*"}
    )
    try:
        with urllib.request.urlopen(request, timeout=45) as response:
            return response.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as error:
        raise SystemExit("buildkite %d for %s" % (error.code, url)) from error
    except urllib.error.URLError as error:
        raise SystemExit("buildkite unreachable for %s: %s" % (url, error.reason)) from error


def build_numbers(page, org, pipeline):
    pattern = re.compile(
        r'href="/%s/%s/builds/(\d+)"' % (re.escape(org), re.escape(pipeline))
    )
    numbers = []
    for row in BUILD_ROW.findall(page):
        found = pattern.search(row)
        if found and found.group(1) not in numbers:
            numbers.append(found.group(1))
    return numbers


def matches(text, query):
    return not query or query.lower() in (text or "").lower()


def main():
    params = read_inputs().get("params", {})
    org = str(params.get("org", "vllm")).strip() or "vllm"
    pipeline = str(params.get("pipeline", "ci")).strip() or "ci"
    query = str(params.get("query", "nightly")).strip()
    days = str(params.get("days", "7")).strip() or "7"
    since = str(params.get("since", "")).strip()
    try:
        limit = int(str(params.get("max_runs", "3")).strip())
    except ValueError as error:
        raise SystemExit("param max_runs is not an integer: %s" % error) from error
    limit = max(1, min(limit, 6))

    query_params = {"created_from_days": days, "state": "failed"}
    if query:
        query_params["query"] = query
    listing = "%s/%s/%s/builds?%s" % (
        SITE,
        urllib.parse.quote(org),
        urllib.parse.quote(pipeline),
        urllib.parse.urlencode(query_params),
    )
    page = fetch(listing)

    selected = []
    newest = since
    for number in build_numbers(page, org, pipeline)[:25]:
        detail_url = "%s/%s/%s/builds/%s.json" % (
            SITE,
            urllib.parse.quote(org),
            urllib.parse.quote(pipeline),
            number,
        )
        try:
            detail = json.loads(fetch(detail_url))
        except SystemExit:
            continue
        if detail.get("state") != "failed":
            continue
        message = detail.get("message") or ""
        branch = detail.get("branch_name") or ""
        if not matches(message, query) and not matches(branch, query):
            continue
        created = detail.get("created_at") or ""
        if since and created <= since:
            continue
        selected.append((created, number))
        if created > newest:
            newest = created

    selected.sort(reverse=True)
    builds = [number for _, number in selected[:limit]]

    print(json.dumps({"builds": builds, "newest_created_at": newest}))


if __name__ == "__main__":
    main()
