# crucible, goal-directed autoresearch loops over real systems. The engine is domain-neutral;
# domain packs live in their own (private or public) repos and are mounted at runtime.
# See README.md and docs/ (the mdbook) for the architecture.

set shell := ["bash", "-uc"]

cargo_bin := env_var_or_default("CARGO_HOME", env_var("HOME") + "/.cargo") + "/bin"

# List recipes.
default:
    @just --list

# The OpenShell fork rev pinned in Cargo.lock (openshell-core's git source). The runtime image
# takes it as --build-arg OPENSHELL_REV so its gateway/CLI match the rev crucible's gRPC
# client compiled against, e.g.:
#   docker build -f docker/Containerfile.runtime --build-arg OPENSHELL_REV=$(just openshell-rev) .
openshell-rev:
    @cargo xtask openshell-rev

# Build the mdBook doc site (docs/ -> book/). Same mdbook version as CI.
book:
    mdbook build

# Serve the docs locally with live reload; opens a browser.
book-serve:
    mdbook serve --open

# Symlink the generic control-plane nu tools (tools/*.nu: stop/steer/escalate/session/
# goal-from-issue) onto PATH as bare names, so edits to a .nu are live.
install-tools:
    mkdir -p "{{cargo_bin}}"
    for f in tools/*.nu; do [ -e "$f" ] && ln -sf "$PWD/$f" "{{cargo_bin}}/$(basename "$f" .nu)"; done
    @echo "linked tools -> {{cargo_bin}}"

# Install the workflow Starlark language server, `crucible-lsp`, onto PATH. See editors/README.md.
lsp-install:
    cargo install --locked --path crucible-lsp
    crucible-lsp --version

# Package the VS Code extension and install it with an editor's CLI: `code`, `cursor`, `codium`...
vscode-install editor="code":
    cd editors/vscode && bun install --frozen-lockfile && bun run check && bun run build && bun run package
    {{editor}} --install-extension editors/vscode/crucible-starlark.vsix --force

# Install the Claude Code plugin for `crucible-lsp`. A running session needs `/reload-plugins`.
claude-install:
    claude plugin marketplace add ./editors/claude-code
    claude plugin install crucible-lsp@crucible

# Remove build artifacts, including the nested workspaces that keep their own target dir.
clean:
    cargo clean
    cargo clean --manifest-path crucible-desktop/Cargo.toml
    cargo clean --manifest-path crucible-kueue-py/Cargo.toml
    cargo clean --manifest-path examples/report/ui/report/Cargo.toml
    cargo clean --manifest-path examples/stack/ui/stack/Cargo.toml

# Build the whole Rust workspace, the scored loop included.
build-loop:
    cd crucible-controller/ui && bun install --frozen-lockfile && bun run build
    cargo build --release --features crucible/autoresearch

# Score the agent-stream decoder (examples/selfhost's gate): ns/line over the synthetic corpus.
bench-stream:
    cargo bench -p crucible-harness --bench stream_json -q

# Check the Veil models under formal/: model checking and the SMT invariant proofs run in the build.
formal:
    cd formal && lake build

# Break each executor rule in a copy of the model and require a violation for every one.
formal-mutants:
    python3 formal/mutate.py

# Build crucible-runner: the engine binary that runs a playbook's commands and calls no model
# (ADR-0079).
runner:
    cargo build --release --locked -p crucible-runner

# Package crucible-runner as a container image. The platform defaults to the arm64 cluster;
# `just runner-image linux/amd64` builds the x86_64 image.
runner-image platform="linux/arm64" tag="crucible-runner:local":
    podman build --platform {{platform}} -f docker/Containerfile.runner -t {{tag}} .

# Lint + test the Rust workspace.
lint:
    cargo fmt --check && cargo clippy --workspace --all-targets --all-features && cargo clippy -p crucible --all-targets && cargo test --workspace --all-features && cargo test -p crucible

# Module dependency graph of one crate (crucible by default; `--root crucible-controller/src`
# for the controller): cycles, fan-in/out, duplicate item names. `just modgraph --check` fails
# on any module cycle; CI runs that over both crates.
modgraph *ARGS:
    cargo run --quiet -p xtask -- modgraph {{ARGS}}

# Scoped controller dev loop: build/test/lint only crucible-controller. The sqlx tests need a
# Postgres at DATABASE_URL (`just dev-pg`) and SQLX_OFFLINE=true so the macros compile against
# the checked-in `.sqlx/` cache rather than whatever the dev database was last migrated to.
build-controller:
    SQLX_OFFLINE=true cargo build -p crucible-controller
    SQLX_OFFLINE=true cargo build -p crucible-controller --features autoresearch

test-controller:
    SQLX_OFFLINE=true cargo test -p crucible-controller
    SQLX_OFFLINE=true cargo test -p crucible-controller --features autoresearch
    SQLX_OFFLINE=true cargo test -p crucible-controller --features autoresearch --lib -- --ignored an_idle_tick_creates_no_span_but_an_ingest_still_traces

lint-controller:
    cargo fmt --check && SQLX_OFFLINE=true cargo clippy -p crucible-controller -p crux --all-targets --all-features -- -D warnings
    SQLX_OFFLINE=true cargo clippy -p crucible-controller -p crux --all-targets -- -D warnings

# A throwaway Postgres for the controller's sqlx tests (DATABASE_URL=postgres://postgres:ci@localhost:55432/crucible).
dev-pg:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! docker inspect crucible-test-pg >/dev/null 2>&1; then
        docker run -d --name crucible-test-pg -e POSTGRES_PASSWORD=ci -e POSTGRES_DB=crucible \
            -p 55432:5432 postgres:16 -c max_connections=400 >/dev/null
        echo "created crucible-test-pg"
    else
        docker start crucible-test-pg >/dev/null
    fi
    echo "DATABASE_URL=postgres://postgres:ci@localhost:55432/crucible"

# Run Jaeger on http://localhost:16686, taking OTLP spans on :4318. Start `just controller-local`
# with OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 to send it every call poll and forge request.
traces:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! podman container exists crucible-jaeger; then
        podman run -d --rm --name crucible-jaeger -p 16686:16686 -p 4318:4318 \
            docker.io/jaegertracing/jaeger:2.23.0 >/dev/null
    fi
    echo "http://localhost:16686"

# A throwaway SeaweedFS S3 gateway for the controller's object-storage tests.
dev-s3:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! docker inspect crucible-test-seaweedfs >/dev/null 2>&1; then
        docker run -d --name crucible-test-seaweedfs -p 58333:8333 \
            chrislusf/seaweedfs:4.00 server -s3 -s3.port=8333 -dir=/data -master.volumeSizeLimitMB=64 >/dev/null
        echo "created crucible-test-seaweedfs"
    else
        docker start crucible-test-seaweedfs >/dev/null
    fi
    echo "CRUCIBLE_TEST_S3_ENDPOINT=http://127.0.0.1:58333"

# See docs/controller-local.md.
# Run the controller on this machine: embedded Postgres, no auth, no Vault, no cluster.
controller-local port="8870" user=env_var("USER"):
    #!/usr/bin/env bash
    set -euo pipefail
    (cd crucible-controller/ui && bun install --frozen-lockfile && bun run build)
    SQLX_OFFLINE=true cargo build -p crucible -p crucible-controller -p crux --bins \
        --features crucible-controller/embedded-db
    bin="${CARGO_TARGET_DIR:-$PWD/target}/debug"
    state="${XDG_STATE_HOME:-$HOME/.local/state}/crucible-controller"
    mkdir -p "$state"
    hooks="${HOOKS_PORT:-8871}"
    if [ ! -s "$state/webhook.key" ]; then
        (umask 077 && head -c 32 /dev/urandom | base64 > "$state/webhook.key")
    fi
    if [ -z "${OPENSHELL_PODMAN_SOCKET:-}" ] && command -v podman >/dev/null \
        && podman machine inspect >/dev/null 2>&1; then
        export OPENSHELL_PODMAN_SOCKET=$(podman machine inspect --format '{{"{{"}}.ConnectionInfo.PodmanSocket.Path{{"}}"}}')
    fi
    echo "UI  http://127.0.0.1:{{port}} as {{user}}"
    echo "Webhook deliveries http://127.0.0.1:$hooks/hooks/<id>"
    echo "CLI {{ if port != "8870" { "CONTROLLER_URL=http://127.0.0.1:" + port + " " } else { "" } }}$bin/crux whoami"
    exec env -u CONTROLLER_API_TOKEN -u CONTROLLER_OIDC_ISSUER -u VAULT_ADDR \
        KUBECONFIG=/dev/null \
        DATABASE_URL=embedded \
        CONTROLLER_API_ADDR=127.0.0.1:{{port}} \
        CONTROLLER_PUBLIC_URL=http://127.0.0.1:{{port}} \
        CONTROLLER_HOOKS_ADDR=127.0.0.1:$hooks \
        CONTROLLER_HOOKS_PUBLIC_URL=http://127.0.0.1:$hooks \
        CONTROLLER_WEBHOOK_KEY_FILE="$state/webhook.key" \
        CONTROLLER_DEV_IDENTITY={{user}} \
        CONTROLLER_ADMINS={{user}} \
        CONTROLLER_SESSION_SECURE=false \
        CONTROLLER_PLAYBOOK_EXECUTOR=local \
        CONTROLLER_CALLS_GITHUB_TOKEN=person \
        CONTROLLER_CALLS_GITLAB_TOKEN=person \
        CONTROLLER_GITLAB_HOSTS="${CONTROLLER_GITLAB_HOSTS:-gitlab.com}" \
        CONTROLLER_SCOPE_EXECUTOR=disabled \
        CONTROLLER_STATE_DIR="$state" \
        CRUCIBLE_BIN="$bin/crucible" \
        RUST_LOG="${RUST_LOG:-info}" \
        "$bin/crucible-controller" autopilot

# The ci call dispatches CALLS_DEMO_REPO (owner/name) with the linked GitHub token, else `gh auth token`.
# Save examples/calls/{child,parent} as drafts on `just controller-local`, launch the parent.
calls-example port="8870" max_cost="1" max_time="30m":
    #!/usr/bin/env bash
    set -euo pipefail
    repo="${CALLS_DEMO_REPO:-}"
    [[ "$repo" =~ ^[A-Za-z0-9-]+/[A-Za-z0-9._-]+$ ]] || {
        echo "set CALLS_DEMO_REPO to the owner/name of the repository the ci call dispatches (examples/calls/README.md)" >&2
        exit 1
    }
    parent=$(mktemp -d)
    trap 'rm -rf "${parent:?}"' EXIT
    cp -R examples/calls/parent/. "$parent"
    for file in workflow.star workflow-agent.star; do
        sed -i.orig "s#OWNER/REPO#$repo#g" "$parent/$file"
        rm "${parent:?}/${file:?}.orig"
    done
    if grep -rq "OWNER/REPO" "$parent"; then
        echo "calls-parent: a file still names OWNER/REPO" >&2
        exit 1
    fi
    SQLX_OFFLINE=true cargo build -q -p crux --bin crux
    crux="${CARGO_TARGET_DIR:-$PWD/target}/debug/crux"
    unset CONTROLLER_API_TOKEN
    export CONTROLLER_URL=http://127.0.0.1:{{port}} CONTROLLER_CONFIG=/dev/null
    gh auth status >/dev/null 2>&1 || { echo "gh is not logged in: the ci call needs it" >&2; exit 1; }
    save() {
        local id=$1 dir=$2 description=$3 base saved
        if ! "$crux" draft-log "$id" --json >/dev/null 2>&1; then
            "$crux" draft-create "$id" --description "$description" --json >/dev/null
        fi
        base=$("$crux" draft-log "$id" --json | jq '[.[].version] | max')
        saved=$("$crux" draft-push "$id" "$dir" --base-version "$base" --json)
        if [ "$(jq -r '.error // empty' <<<"$saved")" ]; then
            echo "$id: $(jq -r .error <<<"$saved")" >&2
            exit 1
        fi
        jq -r --arg id "$id" '"\($id) v\(.version)" + ([.diagnostics[]? | "\n  \(.file // ""):\(.line // ""): \(.message)"] | join(""))' <<<"$saved"
    }
    save calls-child examples/calls/child "Digest notes under a label and a JSON config"
    save calls-parent "$parent" "Call calls-child and a GitHub workflow on $repo"
    "$crux" draft-files calls-parent --json | jq -e '.files | has("calls.lock")' >/dev/null \
        || { echo "calls-parent: the controller saved no calls.lock" >&2; exit 1; }
    "$crux" draft-launch calls-parent --max-cost {{max_cost}} --max-time {{max_time}} --json | jq -r .key

# Save examples/calls/gitlab as the `calls-gitlab` draft on `just controller-local` and launch it.
# CALLS_GITLAB_PROJECT is <host>/<group>/<project>, a project holding examples/calls/gitlab/ci/.gitlab-ci.yml
# on main; the call uses your desktop GitLab sign-in, else `glab`. The host must be in
# CONTROLLER_GITLAB_HOSTS.
calls-gitlab-example port="8870" max_cost="1" max_time="30m":
    #!/usr/bin/env bash
    set -euo pipefail
    target="${CALLS_GITLAB_PROJECT:-}"
    [[ "$target" =~ ^([a-z0-9.-]+(:[0-9]+)?)/([A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)+)$ ]] || {
        echo "set CALLS_GITLAB_PROJECT to <host>/<group>/<project> (examples/calls/README.md)" >&2
        exit 1
    }
    host="${BASH_REMATCH[1]}" project="${BASH_REMATCH[3]}"
    pack=$(mktemp -d)
    trap 'rm -rf "${pack:?}"' EXIT
    cp -R examples/calls/gitlab/. "$pack"
    rm -rf "${pack:?}/ci"
    sed -i.orig "s#GITLAB_HOST#$host#; s#GITLAB_PROJECT#$project#" "$pack/workflow.star"
    rm "${pack:?}/workflow.star.orig"
    SQLX_OFFLINE=true cargo build -q -p crux --bin crux
    crux="${CARGO_TARGET_DIR:-$PWD/target}/debug/crux"
    unset CONTROLLER_API_TOKEN
    export CONTROLLER_URL=http://127.0.0.1:{{port}} CONTROLLER_CONFIG=/dev/null
    id=calls-gitlab
    if ! "$crux" draft-log "$id" --json >/dev/null 2>&1; then
        "$crux" draft-create "$id" --description "Run a GitLab pipeline on $host/$project" --json >/dev/null
    fi
    base=$("$crux" draft-log "$id" --json | jq '[.[].version] | max')
    saved=$("$crux" draft-push "$id" "$pack" --base-version "$base" --json)
    if [ "$(jq -r '.error // empty' <<<"$saved")" ]; then
        echo "$id: $(jq -r .error <<<"$saved")" >&2
        exit 1
    fi
    jq -r --arg id "$id" '"\($id) v\(.version)" + ([.diagnostics[]? | "\n  \(.file // ""):\(.line // ""): \(.message)"] | join(""))' <<<"$saved"
    "$crux" draft-files "$id" --json | jq -e '.files | has("calls.lock")' >/dev/null \
        || { echo "$id: the controller saved no calls.lock" >&2; exit 1; }
    "$crux" draft-launch "$id" --max-cost {{max_cost}} --max-time {{max_time}} --json | jq -r .key

# Launch a Konflux demo pack: `konflux-watch` watches the pull request builds of a ModelExpress
# commit (params '{"commit":"<sha>"}'); `konflux-pr` pushes to a reused pull request first, with
# your own git and gh logins. Start `just controller-local` with
# CONTROLLER_CALLS_TEKTON_CLUSTERS=konflux=<kubeconfig>, CONTROLLER_CALLS_TEKTON_RESULTS=konflux=<url>
# and CONTROLLER_CALLS_TEKTON_GRANTS=konflux/<namespace>=user:<your login>.
konflux-example pack params='{}' port="8870" max_time="2h":
    #!/usr/bin/env bash
    set -euo pipefail
    [ -d "examples/{{pack}}" ] || { echo "no pack examples/{{pack}}" >&2; exit 1; }
    SQLX_OFFLINE=true cargo build -q -p crux --bin crux
    crux="${CARGO_TARGET_DIR:-$PWD/target}/debug/crux"
    unset CONTROLLER_API_TOKEN
    export CONTROLLER_URL=http://127.0.0.1:{{port}} CONTROLLER_CONFIG=/dev/null
    id={{pack}}
    if ! "$crux" draft-log "$id" --json >/dev/null 2>&1; then
        "$crux" draft-create "$id" --description "Konflux demo: {{pack}}" --json >/dev/null
    fi
    base=$("$crux" draft-log "$id" --json | jq '[.[].version] | max')
    saved=$("$crux" draft-push "$id" "examples/{{pack}}" --base-version "$base" --json)
    if [ "$(jq -r '.error // empty' <<<"$saved")" ]; then
        echo "$id: $(jq -r .error <<<"$saved")" >&2
        exit 1
    fi
    jq -r --arg id "$id" '"\($id) v\(.version)" + ([.diagnostics[]? | "\n  \(.file // ""):\(.line // ""): \(.message)"] | join(""))' <<<"$saved"
    "$crux" draft-launch "$id" --params '{{params}}' --max-cost 0.01 --max-time {{max_time}} --json | jq -r .key

# Regenerate the controller UI's OpenAPI spec + typed client (build artifacts, not committed):
# `cargo run -p crucible-controller --bin openapi-spec` -> openapi.json -> openapi-typescript.
# The UI's dev/check/test/build scripts run this themselves via pre-hooks.
ui-types:
    cd crucible-controller/ui && bun run generate

# Regenerate the sandbox images under images/generated/ (one Containerfile and one INTRO.md per
# image) from images/features/ + images/matrix.toml.
gen-images:
    cargo xtask images gen

# Regenerate crucible-kueue's LLMWorkloadEnvironment types (the `environments` feature) from the
# operator's CRD at the pinned commit. Needs `cargo install kopium`.
gen-environment-crd rev="510f17cdcf2b090f70c2e2112bc0fc65d0546c0d":
    curl -fsSL https://raw.githubusercontent.com/kylape/llm-workload-environment-operator/{{rev}}/config/crd/bases/llm.redhat.com_llmworkloadenvironments.yaml \
        | kopium -f - --derive Default --derive PartialEq \
            --elide LlmWorkloadEnvironmentStatusHostedClusterRef \
            --elide LlmWorkloadEnvironmentStatusNodePoolRef \
            --elide LlmWorkloadEnvironmentStatusSnoVirtualMachineRef \
        | sed '1,3s|^// |//! |' \
        | rustfmt --edition 2024 > crucible-kueue/src/environment/crd.rs

# Spin up a local kind cluster with Kueue and llm-workload-environment-operator for vCluster e2e.
kueue-env-kind-up:
    scripts/kueue-env-kind.sh up

# Run crucible-kueue's vCluster environment e2e test against the local kind cluster.
kueue-env-kind-test:
    scripts/kueue-env-kind.sh test

# Delete the local kind cluster created by kueue-env-kind-up.
kueue-env-kind-down:
    scripts/kueue-env-kind.sh down

# Set up the quay.io organisation the images are pushed to: repositories, the read team, the CI
# robot and its Actions secrets, and the pull Secret. Prompts for a Quay token and before each
# change; `just quay-setup --dry-run` only prints them (scripts/quay-setup.sh).
quay-setup *args:
    scripts/quay-setup.sh {{args}}

# Regenerate docs/dsl-reference.md from the compiler's DSL tables (the pre-commit hook's job,
# for when you want it without a commit).
dsl-docs:
    ./scripts/dsl-docs.sh

# Regenerate docs/loop-states.md and docs/plan-states.md from the engine's transition tables.
state-docs:
    ./scripts/state-docs.sh

# Render the published RFCs from gov/ (the pre-commit hook's job, without a commit).
gov-docs:
    govctl render rfc

# Run the pre-commit hooks over the whole tree (prek: https://github.com/j178/prek).
hooks:
    prek run --all-files

# End-to-end proof of forge-layer-capture: throwaway registry:2 + unprivileged userns capture in a
# Linux container (add a file, delete one) + docker-run verification of the derived digest ref.
# Observable step by step; re-runs are fast (cargo caches in named docker volumes).
forge-capture-e2e:
    scripts/forge-capture-e2e.sh

# Tests the CI job selection (`cargo xtask ci plan`) against its rules and this tree.
ci-jobs-test:
    scripts/ci-jobs-test.sh

# End-to-end proof of the pod executor on a throwaway kind cluster: the controller from this
# checkout launches command-only drafts and playbooks as pods, across restarts and contract
# mismatches (scenarios in the script header). Needs docker, kind, kubectl, jq, curl, git, shasum.
# KEEP=1 leaves the cluster, registry, and Postgres up.
kind-e2e:
    scripts/kind-e2e.sh

# End-to-end proof of a revise loop through a real OpenShell sandbox on local podman, with a
# model-free `claude` image (examples/revise-loop). Needs podman, openshell, openshell-gateway.
revise-loop-e2e:
    scripts/revise-loop-e2e.sh

# End-to-end proof that a sandboxed agent reaches crucible-kueue with an agent token its own
# supervisor obtained: a controller in the cluster dispatches e2e/kueue/pack, and the script checks
# the issued token, the Job and the agent's whoami (scenario in the script header). Images come
# from docker/Containerfile.runtime-selfcontained, docker/Containerfile.controller-selfcontained on
# top of it, and docker/Containerfile.kueue, built from this checkout. KEEP=1 leaves everything
# behind. It runs on OpenShift or plain Kubernetes (detected); the script header lists the
# per-platform values the environment may set (PLATFORM, SPIRE_NS, CLUSTER_QUEUE,
# ANTHROPIC_KEY_FILE, ...).
kueue-e2e context loop_image kueue_image controller_image pull_secret push_repo anthropic_base_url anthropic_key_secret="" sandbox_scc_role="" loop_scc_role="" pack="e2e/kueue/pack":
    PACK={{pack}} CONTEXT={{context}} LOOP_IMAGE={{loop_image}} KUEUE_IMAGE={{kueue_image}} \
        CONTROLLER_IMAGE={{controller_image}} PULL_SECRET={{pull_secret}} PUSH_REPO={{push_repo}} \
        ANTHROPIC_BASE_URL={{anthropic_base_url}} ANTHROPIC_KEY_SECRET={{anthropic_key_secret}} \
        SANDBOX_SCC_ROLE={{sandbox_scc_role}} LOOP_SCC_ROLE={{loop_scc_role}} scripts/kueue-e2e.sh

# A loop image for the kueue e2e of an engine-only change: this checkout's `crucible` over <base>,
# a published runtime image whose Cargo.lock matches (docker/Containerfile.runtime-overlay). Builds
# on <context> with the buildit CLI and prints the digest-pinned ref last. Further arguments go to
# buildit, e.g. `--cache-hostpath <path> --node <node>` to keep the cargo cache between builds.
runtime-overlay context namespace base tag *args:
    buildit build {{tag}} --kubecontext {{context}} -n {{namespace}} \
        -f docker/Containerfile.runtime-overlay -c . --build-arg BASE={{base}} \
        --request cpu=32 --request memory=64Gi {{args}}

# kueue-e2e with a cluster's values from e2e/kueue/clusters/<name>.env (git-ignored; copy
# openshift.env.example or kubernetes.env.example). Pass pack= to launch another pack.
kueue-e2e-cluster name loop_image kueue_image controller_image pack="e2e/kueue/pack":
    set -a && . e2e/kueue/clusters/{{name}}.env && set +a && \
        PACK={{pack}} LOOP_IMAGE={{loop_image}} KUEUE_IMAGE={{kueue_image}} \
        CONTROLLER_IMAGE={{controller_image}} scripts/kueue-e2e.sh

# The kueue e2e's pi session pack on <name>: two pi turns share one conversation across two fresh
# sandboxes and a third task takes a repair turn (e2e/kueue/pi-session-pack). Its verify task
# passes only when the second turn reports a codeword only the first was told.
pi-session-e2e name loop_image kueue_image controller_image:
    PARAMS="{\"codeword\": \"cw-$(openssl rand -hex 12)\"}" \
        just kueue-e2e-cluster {{name}} {{loop_image}} {{kueue_image}} {{controller_image}} e2e/kueue/pi-session-pack

# The kueue e2e's task pack on <name>: a command task with no agent runs GPU Jobs on two queues
# and serves a LeaderWorkerSet through crucible-kueue with its task token, on loop pods that carry
# an SVID of their own (scripts/kueue-e2e.sh, TASKS=1).
kueue-task-e2e name loop_image kueue_image controller_image:
    set -a && . e2e/kueue/clusters/{{name}}.env && set +a && \
        TASKS=1 MAX_TIME=60m TIMEOUT_SECS=3600 LOOP_IMAGE={{loop_image}} KUEUE_IMAGE={{kueue_image}} \
        CONTROLLER_IMAGE={{controller_image}} scripts/kueue-e2e.sh

# Run examples/blocks from a clean workspace: a loop, a mapped block, and a transient submit that
# waits 30 s before its rerun.
example-blocks:
    rm -rf examples/blocks/workspace examples/blocks/state
    cargo run -q -p crucible -- plan run --manifest examples/blocks/crucible.toml --max-cost 1 --max-time 5m

# The verifier of examples/optimize-loop against real report, evidence and image files, and the
# pack compiled in both variants.
optimize-loop-test:
    python3 -m unittest discover -s examples/optimize-loop/verify
    SQLX_OFFLINE=true cargo test -q -p crucible --test it optimize_loop_example::

# examples/optimize-loop on <name> through the kueue e2e's harness: the agent builds, benchmarks
# on Kueue and iterates, and the pack's verify task checks its report against the evidence. params
# is the launch's --params, e.g. '{"gpu": "true"}'.
optimize-loop-e2e name loop_image kueue_image controller_image params="":
    MAX_COST=10 MAX_TIME=120m TIMEOUT_SECS=9000 PARAMS='{{params}}' \
        just kueue-e2e-cluster {{name}} {{loop_image}} {{kueue_image}} {{controller_image}} examples/optimize-loop

# Launch examples/optimize-loop on a running controller whose runs get buildit and crucible-kueue,
# and wait for the verify task's verdict (scripts/optimize-loop.sh).
optimize-loop context ctl_ns gpu="false" rounds="3" min_speedup="5":
    CONTEXT={{context}} CTL_NS={{ctl_ns}} GPU={{gpu}} ROUNDS={{rounds}} MIN_SPEEDUP={{min_speedup}} \
        scripts/optimize-loop.sh

# examples/vllm-build-bench's replay and informer against real git checkouts and a C++ compiler,
# and the pack compiled to its step chain.
vllm-build-bench-test:
    cargo test -q -p buildit --test it vllm_build_bench::
    SQLX_OFFLINE=true cargo test -q -p crucible --test it vllm_build_bench_example::

# Spoke smoketest (hub-spoke delegated jobs): submit a CPU-only sentinel Job to <cluster> through
# the full production submit/stream/parse path and print the typed result JSON. `cluster` is a
# [clusters.<name>] entry in the deploy profile; pass `context` to run it against a local
# kubecontext instead of the in-cluster fleet secret:
#   just spoke-smoke gpu-east crucible-system crucible-measure my-kubecontext
spoke-smoke cluster namespace="crucible-system" queue="crucible-measure" context="":
    cargo run -q -p crucible-broker --bin crucible-broker -- spoke-smoke {{cluster}} \
      --namespace {{namespace}} --queue {{queue}} {{ if context != "" { "--context " + context } else { "" } }}

# Steer a running loop: append guidance picked up before the next iteration (audited).
steer text source="operator": install-tools
    steer "{{text}}" --source {{source}}

# Park a running loop: it keeps its best, then exits.
stop source="operator": install-tools
    stop --source {{source}}

# Read-only JSON snapshot of the running (or finished) loop session.
session ws="workspace": install-tools
    session --workspace {{ws}}

# Build the DiffusionGemma structured-reads vLLM image on waldorf; prints the build job's name.
route-serving-image tag="dgemma-reads" namespace="weaton-dev" context="coreweave-waldorf":
    buildit build quay.io/wseaton/vllm:{{tag}} -n {{namespace}} --kubecontext {{context}} \
        -c examples/route/serving -f Containerfile --mode job --request cpu=8 --request memory=32Gi

# Deploy that image with the System One server in front of it, and wait for it to load the model.
route-serving-deploy image namespace="weaton-dev" context="coreweave-waldorf":
    sed 's|image: IMAGE|image: {{image}}|' examples/route/serving/deploy.yaml \
        | kubectl --context {{context}} -n {{namespace}} apply -f -
    kubectl --context {{context}} -n {{namespace}} rollout status deploy/dgemma-systemone --timeout=45m

# Forward the System One endpoint to localhost:8011 for `examples/route`.
route-serving-forward namespace="weaton-dev" context="coreweave-waldorf":
    kubectl --context {{context}} -n {{namespace}} port-forward svc/dgemma-systemone 8011:8011

# Remove the deployment and free its GPU.
route-serving-down namespace="weaton-dev" context="coreweave-waldorf":
    kubectl --context {{context}} -n {{namespace}} delete deploy/dgemma-systemone svc/dgemma-systemone --ignore-not-found

# Build the report example's view plugin into examples/report/ui/report.wasm, with the paths
# the compiler embeds rewritten so the module carries none from this machine.
example-report-view:
    RUSTFLAGS="--remap-path-prefix=$HOME=/home --remap-path-prefix={{ justfile_directory() }}=." cargo build --release --target wasm32-unknown-unknown --manifest-path examples/report/ui/report/Cargo.toml --target-dir target/view-plugins
    cp target/view-plugins/wasm32-unknown-unknown/release/report_view.wasm examples/report/ui/report.wasm

# Build the stack example's live view plugin, a falling-block game, into its pack.
example-stack-view:
    RUSTFLAGS="--remap-path-prefix=$HOME=/home --remap-path-prefix={{ justfile_directory() }}=." cargo build --release --target wasm32-unknown-unknown --manifest-path examples/stack/ui/stack/Cargo.toml --target-dir target/view-plugins
    cp target/view-plugins/wasm32-unknown-unknown/release/stack_view.wasm examples/stack/ui/stack.wasm

# Run the report example's view plugin tests natively.
example-report-test:
    cargo test --locked --manifest-path examples/report/ui/report/Cargo.toml --target-dir target/view-plugins

# Run the stack example's view plugin tests natively.
example-stack-test:
    cargo test --locked --manifest-path examples/stack/ui/stack/Cargo.toml --target-dir target/view-plugins

# Type-check the report-ts example's view plugin and write the JavaScript the app runs.
example-report-ts-view:
    npx --yes -p typescript@5.9.3 tsc --strict --noEmitOnError --target es2022 --module es2022 --lib es2022 --outDir examples/report-ts/ui crucible-view/js/crucible-view.d.ts examples/report-ts/ui/report.ts

# Fetch the engine JavaScript view plugins run in, which the desktop app is built with: Javy's
# QuickJS module, checked against its digest.
desktop-js-engine:
    sh crucible-desktop/js-engine.sh

# Open the desktop app (Crucible Playbooks), its own Cargo workspace on Rune.
desktop-run:
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    cd crucible-desktop && cargo run

# Build the release binary and open it as a bundled .app with the dock icon, crucible-lsp inside.
desktop-release *args:
    cargo build --release -p crucible-lsp
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    cd crucible-desktop && cargo build --release
    sh crucible-desktop/macos-bundle.sh
    open "crucible-desktop/target/release/Crucible Playbooks.app" --args {{ args }}

# Build the release .app of an unmerged feature and open it: "Crucible Playbooks (<name>)" with
# the green icon and its own bundle id, beside any installed release. `just desktop-feature runs-view`.
desktop-feature name *args:
    cargo build --release -p crucible-lsp
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    cd crucible-desktop && cargo build --release
    FEATURE="{{ name }}" sh crucible-desktop/macos-bundle.sh
    open "crucible-desktop/target/release/Crucible Playbooks ({{ name }}).app" --args {{ args }}

# Build and install the release .app, crucible-lsp inside, into ~/Applications.
desktop-install:
    cargo build --release -p crucible-lsp
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    cd crucible-desktop && cargo build --release
    sh crucible-desktop/macos-bundle.sh
    mkdir -p ~/Applications
    rm -rf "$HOME/Applications/Crucible Playbooks.app"
    ditto "crucible-desktop/target/release/Crucible Playbooks.app" "$HOME/Applications/Crucible Playbooks.app"
    open ~/Applications/"Crucible Playbooks.app"

# Hot-reload dev loop: patches src/ui.rs in the open window, rebuilds and relaunches on
# anything else. Needs Python >= 3.13 (rune-dev uses PurePosixPath.full_match).
desktop-hot:
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    python3.14 vendor/rune/scripts/rune-dev \
        --manifest-path crucible-desktop/Cargo.toml --patch 'src/ui/*.rs' --local -- --scene local

# Build the image the desktop app's drafting agent runs in, for the local OpenShell gateway.
desktop-agent-image:
    podman build -t localhost/crucible-agent -f crucible-desktop/sandbox/Containerfile .

# Format, lint and test the desktop app.
desktop-check:
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    cd crucible-desktop && cargo fmt --check && cargo clippy --all-targets --all-features --locked -- -D warnings && cargo test --locked

# Run `desktops` idle desktop apps' workers against the controller at `url` for `secs` and print
# each route's requests a minute per desktop and its 304s; fails over the idle budget
# (crucible-desktop/src/budget.rs). `just desktop-budget http://127.0.0.1:8870 20`.
desktop-budget url desktops="1" secs="120" focused="true":
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    cd crucible-desktop && CRUCIBLE_BUDGET_URL={{ url }} CRUCIBLE_BUDGET_DESKTOPS={{ desktops }} \
        CRUCIBLE_BUDGET_SECS={{ secs }} CRUCIBLE_BUDGET_FOCUSED={{ focused }} \
        cargo test --release --lib budget::tests::idle_desktops_against_a_controller -- --ignored --nocapture

# Lint the desktop app's library, and the crux client under it, for the browser (wasm32, Rune's
# web target).
desktop-web-check:
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    rustup target add wasm32-unknown-unknown
    cargo clippy -p crux --no-default-features --target wasm32-unknown-unknown -- -D warnings
    cargo clippy -p crucible-ci --target wasm32-unknown-unknown -- -D warnings
    cd crucible-desktop && cargo clippy --lib --locked --target wasm32-unknown-unknown -- -D warnings

# Build the desktop app for the browser (dev profile) and serve it on http://localhost:8765,
# forwarding /api to the controller in crux's config with crux's key. Read-only unless
# `just desktop-web --write`. Needs the wasm-bindgen CLI at the version in
# crucible-desktop/Cargo.lock.
desktop-web *args:
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    rustup target add wasm32-unknown-unknown
    cd crucible-desktop && CARGO="$(command -v cargo)" bash ../vendor/rune/scripts/web-build.sh crucible-playbooks --dev --out target/web
    python3 crucible-desktop/web-dev-proxy.py --dir crucible-desktop/target/web {{ args }}

# Build the desktop app for the browser into crucible-controller/next-dist, which the controller
# serves under /next. Release profile unless `just controller-next --dev`.
controller-next *args:
    sh crucible-desktop/rune-patches.sh
    sh crucible-desktop/js-engine.sh
    rustup target add wasm32-unknown-unknown
    cd crucible-desktop && CARGO="$(command -v cargo)" bash ../vendor/rune/scripts/web-build.sh crucible-playbooks --no-html --out ../crucible-controller/next-dist {{ args }}
    cp crucible-desktop/THIRD-PARTY-NOTICES crucible-controller/next-dist/

# Run a command in the Fedora builder (crucible-desktop/linux/Containerfile) with the repo at /src,
# for the host's architecture. Cargo's registry and target directory persist in podman volumes.
[private]
desktop-fedora *cmd:
    podman build -q -t crucible-desktop-fedora crucible-desktop/linux
    podman run --rm -v "$PWD":/src:Z -v crucible-desktop-cargo:/opt/cargo/registry \
        -v crucible-desktop-target:/target -e CARGO_TARGET_DIR=/target -e SQLX_OFFLINE=true \
        -e VERSION -w /src crucible-desktop-fedora sh -euc '{{ cmd }}'

# Lint and test the desktop app on Fedora, in a container.
desktop-linux-check:
    just desktop-fedora 'sh crucible-desktop/rune-patches.sh && sh crucible-desktop/js-engine.sh \
        && cargo build --locked -p crucible-lsp \
        && cd crucible-desktop && cargo clippy --all-targets --all-features --locked -- -D warnings \
        && CRUCIBLE_LSP=/target/debug/crucible-lsp dbus-run-session -- cargo test --locked'

# Install the newest RPM `desktop-linux` built into a Fedora 45 GNOME VM (Lima, crucible-desktop/linux/lima.yaml)
# and open the app in its window. The first run installs GNOME, which takes a while.
desktop-linux-vm:
    #!/usr/bin/env bash
    set -euo pipefail
    dir="$PWD/crucible-desktop/target/linux"
    rpm=$(ls -t "$dir"/*.rpm 2>/dev/null | head -1)
    [ -n "$rpm" ] || { echo "no RPM in $dir: run just desktop-linux first" >&2; exit 1; }
    if ! limactl list -q | grep -qx crucible-fedora; then
        limactl create -y --name crucible-fedora --mount-only "$dir" crucible-desktop/linux/lima.yaml
    fi
    limactl start -y crucible-fedora 2>/dev/null || true
    limactl shell crucible-fedora sh -euc "
        if rpm -q crucible-playbooks >/dev/null; then sudo dnf -y reinstall '$rpm'; else sudo dnf -y install '$rpm'; fi
        uid=\$(id -u)
        until [ -S /run/user/\$uid/wayland-0 ]; do sleep 1; done
        export XDG_RUNTIME_DIR=/run/user/\$uid WAYLAND_DISPLAY=wayland-0 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/\$uid/bus
        pkill -x crucible-playbo || true
        setsid crucible-playbooks >/tmp/crucible-playbooks.log 2>&1 < /dev/null &
    "
    echo "running in the crucible-fedora window; log: limactl shell crucible-fedora cat /tmp/crucible-playbooks.log"

# Build the desktop app's Fedora RPM, in a container, into crucible-desktop/target/linux.
desktop-linux version="0.0.0":
    VERSION={{ version }} just desktop-fedora 'sh crucible-desktop/rune-patches.sh && sh crucible-desktop/js-engine.sh \
        && cargo build --release --locked -p crucible-lsp \
        && (cd crucible-desktop && cargo build --release --locked) \
        && sh crucible-desktop/linux-bundle.sh'

# Prepare a cluster for the gateway isolation e2e (crucible-controller/tests/it/kueue_gateway_e2e.rs): the
# profile's loop and sandbox namespaces, its pull secret copied from `pull_from`, the loop and
# sandbox service accounts (the sandbox one bound to `scc_role`, the ClusterRole granting the
# sandbox SCC), and the gateway RBAC the profile renders.
gateway-e2e-setup context profile manifest pull_from scc_role:
    #!/usr/bin/env bash
    set -euo pipefail
    kc() { oc --context "{{context}}" "$@"; }
    read -r loop_ns sandbox_ns loop_sa sandbox_sa pull < <(python3 -c 'import sys, tomllib; c = tomllib.load(open(sys.argv[1], "rb")); k = c["cluster"]; print(k["loop_namespace"], k["sandbox_namespace"], k["service_account"], k["sandbox_service_account"], c["image"]["pull_secret"])' "{{profile}}")
    for ns in "$loop_ns" "$sandbox_ns"; do
        kc create namespace "$ns" --dry-run=client -o yaml | kc apply -f -
        kc get secret "$pull" -n "{{pull_from}}" -o json \
            | jq 'del(.metadata.namespace, .metadata.resourceVersion, .metadata.uid, .metadata.creationTimestamp, .metadata.ownerReferences, .metadata.managedFields)' \
            | kc apply -n "$ns" -f -
    done
    kc create serviceaccount "$loop_sa" -n "$loop_ns" --dry-run=client -o yaml | kc apply -f -
    kc create serviceaccount "$sandbox_sa" -n "$sandbox_ns" --dry-run=client -o yaml | kc apply -f -
    kc create rolebinding "$sandbox_sa-scc" -n "$sandbox_ns" --clusterrole "{{scc_role}}" \
        --serviceaccount "$sandbox_ns:$sandbox_sa" --dry-run=client -o yaml | kc apply -f -
    cargo run -q -p crucible -- deploy render --manifest "{{manifest}}" --profile "{{profile}}" --no-pin \
        | yq 'select(.kind != "Pod" and .kind != "NetworkPolicy")' | kc apply -f -

# Remove what gateway-e2e-setup created: both namespaces and the rendered cluster-scoped RBAC.
gateway-e2e-teardown context profile manifest:
    #!/usr/bin/env bash
    set -euo pipefail
    kc() { oc --context "{{context}}" "$@"; }
    cargo run -q -p crucible -- deploy render --manifest "{{manifest}}" --profile "{{profile}}" --no-pin \
        | yq 'select(.kind == "ClusterRole" or .kind == "ClusterRoleBinding")' | kc delete --ignore-not-found -f -
    read -r loop_ns sandbox_ns < <(python3 -c 'import sys, tomllib; k = tomllib.load(open(sys.argv[1], "rb"))["cluster"]; print(k["loop_namespace"], k["sandbox_namespace"])' "{{profile}}")
    kc delete namespace "$loop_ns" "$sandbox_ns" --ignore-not-found
