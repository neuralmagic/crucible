//! The DSL's own description of itself: every constructor, its lane, and its keyword arguments.
//!
//! This table is the source the published reference is generated from
//! (`crucible plan dsl-reference`). Tests below tie it to the registered globals and to
//! [`crate::plan::starlark::known_kwargs`], so a constructor cannot be added, renamed, or given a
//! new argument without the reference following it.

mod blocks;
pub mod modules;

use crate::plan::attempt::DeclaredStatus;
use crate::plan::ir::KEPT_INPUT;
use crate::plan::ir::{HISTORY_INPUT, ITEM_INPUT, OUTCOME_INPUT, PARAMS_INPUT, REVISION_INPUT};
use crate::plan::ir::{MAX_REPAIR_CEILING, MAX_ROUNDS_CEILING};
use crucible_contract::decision::MAX_DYNAMIC_OPTIONS;
use crucible_contract::history::MAX_HISTORY_DEPTH;

pub use crate::plan::starlark::namespaces::Lane;

pub struct Kwarg {
    pub name: &'static str,
    pub ty: &'static str,
    pub purpose: String,
    /// What to write instead of a deprecated argument.
    pub replaced_by: Option<&'static str>,
}

impl Kwarg {
    pub(crate) fn new(name: &'static str, ty: &'static str, purpose: impl Into<String>) -> Self {
        Kwarg {
            name,
            ty,
            purpose: purpose.into(),
            replaced_by: None,
        }
    }

    fn deprecated(name: &'static str, ty: &'static str, replaced_by: &'static str) -> Self {
        Kwarg {
            name,
            ty,
            purpose: format!("Deprecated. Write `{replaced_by}`."),
            replaced_by: Some(replaced_by),
        }
    }
}

pub struct Function {
    pub name: &'static str,
    pub lane: Lane,
    pub purpose: &'static str,
    /// The single positional argument a historically-positional constructor takes.
    pub positional: Option<&'static str>,
    pub kwargs: Vec<Kwarg>,
}

/// Knobs shared by every constructor that produces a graph task.
fn task_knobs() -> Vec<Kwarg> {
    vec![
        Kwarg::new(
            "inputs",
            "dict[string, output]",
            "Edition 3 named inputs. References imply dependencies; an empty map selects no upstream values. Omit to preserve legacy whole-output delivery. Agent, skill, command, and evaluate tasks receive selected values through CRUCIBLE_INPUTS_DIR.",
        ),
        Kwarg::new(
            "depends_on",
            "list[task | optional(task) | others()]",
            "Dependencies. Readiness decides execution order; declaration order does not. A task \
             named by `inputs`, `over`, `keyed`, or `when` is a dependency without being listed.",
        ),
        Kwarg::new(
            "needs",
            "str",
            "The substrate capability the task needs, such as `\"decision\"`. The default \
             `\"any\"` runs everywhere. A required task whose capability is unavailable truncates \
             the plan before dispatch; an advisory one is skipped with its dependents.",
        ),
        Kwarg::new(
            "join",
            blocks::JOIN_TYPE,
            "Which dependencies must have passed: `all` every one, `passed` at least one and \
             only those are forwarded, `finished` none — it dispatches once every dependency is \
             terminal, whatever it settled as, unless the run has already halted, and forwards \
             each one as {status, note, output, files}. `settled` is the older spelling.",
        ),
        Kwarg::new(
            "required",
            "bool",
            "False makes the task advisory: it blocks dependents but cannot invalidate the run.",
        ),
        Kwarg::new(
            "isolated",
            "bool",
            "Run in a disposable worktree. File changes are discarded; only JSON output continues.",
        ),
        Kwarg::new(
            "emits",
            "list[str] | dict[str, type]",
            "Result fields the task promises in its JSON output. The dict form also promises each \
             field's type: `\"string\"`, `\"integer\"`, `\"number\"`, `\"boolean\"`, \
             `\"list\"`, `\"object\"`, `\"link\"`, `\"links\"`, or a list of labels the value is \
             one of. A passing output missing a field, or holding one of the wrong type, fails \
             the task. Types are checked where the graph reads them: `over` needs a list, a \
             `top_k` or grade score a number, and a `route(decider = output(...))` question labels it can \
             answer. A `link` is one http(s) url and `links` a list of them, each naming a result \
             the task produced outside the run (a pull request, a pushed branch, an issue), \
             which the run and task views then link out to. A `schema_file(...)` promises a value \
             its JSON Schema admits, and is checked against each consumer exactly: `over` needs \
             `\"type\": \"array\"` with string items (by `type`, `const` or `enum`), a score a \
             numeric `type` with no non-number in its `enum`, and a route a `const`, `enum` or \
             boolean whose every value it can answer. A `when` label such a source can never give \
             is refused.",
        ),
        Kwarg::new(
            "emits_files",
            "list[str] | dict[str, schema | None]",
            "Workspace files the task produces. A task is staged with the declared files of \
             every ancestor that passed, not only its direct dependencies, under \
             `inputs/<producer>/`; a `join = \"finished\"` task also gets those of a direct \
             dependency that failed. JSON outputs, unlike files, come from direct dependencies \
             only. The dict form maps a path to `schema_file(...)` or `None`; a file with a \
             schema must hold JSON the schema admits when the task passes, or the task fails.",
        ),
        Kwarg::new(
            "over",
            blocks::OVER_TYPE,
            "Map the task over a task's emitted list, a given list, or `repeat(N)`.",
        ),
        max_fanout_kwarg(),
        keyed_kwarg(),
        Kwarg::new(
            "revise",
            "send_back(tasks, rounds = N)",
            "The tasks this task sends back when it settles failing. They run again, in dependency \
             order, with the verdict under `revision`, then this task does, until this task stops \
             failing or the rounds are spent. Every task on a path between them and this task is \
             sent back with them. Playbooks only; not with `over`.",
        ),
        Kwarg::deprecated("max_rounds", "int", "revise = send_back(tasks, rounds = N)"),
        Kwarg::new(
            "timeout",
            "str",
            "How long one attempt may run, as `90s`, `10m`, or `2h`. At the limit the attempt's \
             whole process group is killed and the task settles failed with a note naming the \
             limit; it is not retried. The run's `--max-time` bounds every attempt as well, and a \
             playbook refuses a timeout longer than it before dispatching anything.",
        ),
        Kwarg::new(
            "stage",
            "\"iteration\" | \"epilogue\"",
            "`epilogue` runs once after the loop concludes, and only if the run kept a candidate.",
        ),
        Kwarg::new(
            "history",
            "int",
            format!(
                "Read this many earlier runs of the launch series, from 1 to the engine's ceiling \
                 of {MAX_HISTORY_DEPTH}, under `{HISTORY_INPUT}`. A run launched outside a \
                 series gets an empty list. Playbooks only."
            ),
        ),
        when_kwarg(),
        answers_kwarg(),
        otherwise_kwarg(),
    ]
}

fn max_fanout_kwarg() -> Kwarg {
    Kwarg::deprecated("max_fanout", "int", "over = each(producer.field, max = N)")
}

fn keyed_kwarg() -> Kwarg {
    Kwarg::new(
        "keyed",
        "list[producer.field]",
        "Object fields of unmapped dependencies, keyed by item. Each instance receives only its \
         own item's entry in place of the whole field. Needs `over`.",
    )
}

fn when_kwarg() -> Kwarg {
    Kwarg::new(
        "when",
        "question.any_of(...) | question.otherwise() | question",
        "Run only on some answers to one question. A question is one a `route()` asks, named \
         `gate.<id>`, or a field a task emits typed `\"boolean\"` or as a list of labels, named \
         `task.<field>`; a field needs no route, and answers no `when` reads lead nowhere. \
         `.any_of(\"a\", \"b\")` lists the answers: labels the question declares, or \
         `\"uncertain\"`. `.otherwise()` is every answer no other task lists and the question \
         does not `drop`, `\"uncertain\"` included; it is expanded at compile time, an \
         unreachable one is an error, and on a choice whose options come from a field it also \
         stands for every option the choice resolves to and is the only way to route them. A \
         bare yes/no question means `\"yes\"`. Otherwise the task settles `not_taken`: no \
         dispatch, no spend, no effect on validity, and every `all`-join dependent is not taken \
         with it unless it lists the task as `optional(...)`. Rejoin branches with \
         `join = \"passed\"` or `join = \"finished\"`. Playbook and custom workflows only.",
    )
}

fn otherwise_kwarg() -> Kwarg {
    Kwarg::deprecated("otherwise", "bool", "when = question.otherwise()")
}

fn answers_kwarg() -> Kwarg {
    Kwarg::deprecated("answers", "str | list[str]", "when = question.any_of(...)")
}

/// Agent knobs shared by `agent()` and `skill()`.
fn agent_knobs() -> Vec<Kwarg> {
    vec![
        Kwarg::new("harness", "str", "Agent harness, overriding `[agent]`."),
        Kwarg::new("model", "str", "Model, overriding `[agent]`."),
        Kwarg::new("effort", "str", "Reasoning effort, overriding `[agent]`."),
        Kwarg::new(
            "sandbox",
            "str",
            "An `[agent.sandbox.<name>]`: its image, and only the secrets, relay files, broker \
             reach, and egress it lists. Unset runs in the `[agent]` sandbox.",
        ),
        Kwarg::new(
            "session",
            "session | str",
            "Join a durable conversation. A task in a session cannot be isolated.",
        ),
        Kwarg::new(
            "repair",
            "int",
            format!(
                "Repair turns, up to {MAX_REPAIR_CEILING}. When a passing turn's output misses \
                 a declared field or file, or breaks its type or schema, the same session is \
                 resumed with the masked validation notes and asked to fix it in place, then \
                 checked again. Repairs share the attempt's timeout and cost. Default 0; \
                 refused on `command` and `evaluate`."
            ),
        ),
    ]
}

fn name_kwarg() -> Kwarg {
    Kwarg::new("name", "str", "Task identity, unique within the workflow.")
}

fn with(head: Vec<Kwarg>, tail: Vec<Kwarg>) -> Vec<Kwarg> {
    let mut all = head;
    all.extend(tail);
    all
}

/// Every constructor the DSL registers, in the order the reference renders them.
pub fn functions() -> Vec<Function> {
    let mut all = vec![
        Function {
            name: "agent",
            lane: Lane::Common,
            purpose: "An agent turn driven by a prompt.",
            positional: Some("name"),
            kwargs: with(
                with(
                    vec![
                        name_kwarg(),
                        Kwarg::new("prompt", "str", "The turn's prompt."),
                    ],
                    agent_knobs(),
                ),
                task_knobs(),
            ),
        },
        Function {
            name: "skill",
            lane: Lane::Common,
            purpose: "An agent turn whose prompt is a skill's instructions plus its arguments.",
            positional: Some("name"),
            kwargs: with(
                with(
                    vec![
                        name_kwarg(),
                        Kwarg::new(
                            "skill",
                            "str",
                            "Skill directory below the pack; its instructions become the prompt.",
                        ),
                        Kwarg::new("args", "dict", "Arguments appended to the instructions."),
                    ],
                    agent_knobs(),
                ),
                task_knobs(),
            ),
        },
        Function {
            name: "command",
            lane: Lane::Common,
            purpose: "A deterministic shell task in the candidate workspace.",
            positional: Some("name"),
            kwargs: with(
                vec![
                    name_kwarg(),
                    Kwarg::new(
                        "run",
                        "str | dict",
                        "A shell string run through `sh -c`, or `{\"executable\": \"tool\", \"args\": [...]}` executed without shell expansion.",
                    ),
                    Kwarg::new(
                        "execution",
                        "dict",
                        "Execution requirements: `kind` (`process` or `container`), workspace-relative `working_dir`, and optional `resources` with `requests`/`limits` in `cpu_millis`/`memory_mib`. Container execution also requires `image`. Cannot be combined with the image argument.",
                    ),
                    Kwarg::new(
                        "image",
                        "str",
                        "Container image required to execute this command. Runners without container support refuse it.",
                    ),
                ],
                task_knobs(),
            ),
        },
        Function {
            name: "evaluate",
            lane: Lane::Common,
            purpose: "A measurement command. Its last non-empty stdout line is a JSON object; \
                      `pass = false` vetoes the result and numeric `score` feeds `grade()` and \
                      `top_k()`.",
            positional: Some("name"),
            kwargs: with(
                vec![
                    name_kwarg(),
                    Kwarg::new(
                        "run",
                        "str | dict",
                        "A shell string run through `sh -c`, or `{\"executable\": \"tool\", \"args\": [...]}` executed without shell expansion.",
                    ),
                    Kwarg::new(
                        "execution",
                        "dict",
                        "Execution requirements: `kind` (`process` or `container`), workspace-relative `working_dir`, and optional `resources` with `requests`/`limits` in `cpu_millis`/`memory_mib`. Container execution also requires `image`. Cannot be combined with the image argument.",
                    ),
                    Kwarg::new(
                        "image",
                        "str",
                        "Container image required to execute this command. Runners without container support refuse it.",
                    ),
                    Kwarg::new(
                        "threshold",
                        "at_least(n) | at_most(n)",
                        "Grade the emitted score against this bound. `pass = false` fails a score \
                         within it; `pass` cannot pass a score outside it.",
                    ),
                    Kwarg::deprecated(
                        "direction",
                        "\"lower\" | \"higher\"",
                        "threshold = at_least(n) or at_most(n)",
                    ),
                ],
                task_knobs(),
            ),
        },
        Function {
            name: "others",
            lane: Lane::Common,
            purpose: "An entry of `depends_on` that stands for every main-graph task no \
                      `others()` task feeds. With `join = \"finished\"` the task reads how each of \
                      them settled. Not in the epilogue, where `outcome` already carries that.",
            positional: None,
            kwargs: Vec::new(),
        },
        Function {
            name: "task_defaults",
            lane: Lane::Common,
            purpose: "Defaults for `workflow(defaults = ...)`.",
            positional: None,
            kwargs: vec![
                Kwarg::new(
                    "required",
                    "bool",
                    "False makes every task advisory unless it sets `required = True`.",
                ),
                Kwarg::new(
                    "isolated",
                    "bool",
                    "Default `isolated` for agent, skill, command, and evaluate tasks.",
                ),
                Kwarg::new(
                    "timeout",
                    "str",
                    "Default per-attempt timeout (e.g. `10m`) for agent, skill, command, and \
                     evaluate tasks.",
                ),
                Kwarg::new(
                    "repair",
                    "int",
                    format!(
                        "Default repair turns (0 to {MAX_REPAIR_CEILING}) for agent and skill \
                         tasks."
                    ),
                ),
                Kwarg::new(
                    "sandbox",
                    "str",
                    "Default `[agent.sandbox.<name>]` for agent and skill tasks.",
                ),
                Kwarg::new(
                    "join",
                    blocks::JOIN_TYPE,
                    "Default dependency join for agent, skill, command, evaluate, and route tasks.",
                ),
            ],
        },
        Function {
            name: "send_back",
            lane: Lane::Common,
            purpose: "A bounded send-back for `revise`: the tasks a failing reviewer runs again \
                      and how many rounds the loop may take.",
            positional: Some("tasks"),
            kwargs: vec![
                Kwarg::new(
                    "tasks",
                    "task | list[task]",
                    "Where the send-back starts. Every task between these and the reviewer \
                     runs again with them.",
                ),
                Kwarg::new(
                    "rounds",
                    "int",
                    format!(
                        "Round cap, counting the first, from 2 to the engine's ceiling of \
                         {MAX_ROUNDS_CEILING}."
                    ),
                ),
            ],
        },
        Function {
            name: "at_least",
            lane: Lane::Common,
            purpose: "A bound for `evaluate(threshold = ...)` that a score at or above passes.",
            positional: Some("bound"),
            kwargs: vec![Kwarg::new("bound", "number", "The bound.")],
        },
        Function {
            name: "at_most",
            lane: Lane::Common,
            purpose: "A bound for `evaluate(threshold = ...)` that a score at or below passes.",
            positional: Some("bound"),
            kwargs: vec![Kwarg::new("bound", "number", "The bound.")],
        },
        Function {
            name: "report",
            lane: Lane::Common,
            purpose: "Publish a rendered template to a controller-configured destination. The \
                      workflow selects a destination key, never an endpoint or a credential.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new(
                    "destination",
                    "report.Slack() | dict",
                    "The sink to publish to, as `report.Slack()` or `{\"kind\": \"slack\"}`. The controller holds \
                     its endpoint and credential.",
                ),
                Kwarg::new(
                    "template",
                    "str",
                    "Pack file rendered into the card body. Reads `verdict`, `spent_usd`, \
                     `passed`, `failed`, `tasks` (first 20), `run`, `run_url`, and `result`. \
                     Every inserted value is escaped for Slack.",
                ),
                Kwarg::new(
                    "result",
                    "task",
                    "The task whose declared fields the card and `result.output` carry; \
                     `result.status` alone when it did not pass.",
                ),
                Kwarg::new(
                    "severity_field",
                    "str",
                    "A declared field of `result` whose value (\"good\", \"warning\", \
                     \"danger\") picks the card accent; any other value is neutral.",
                ),
                Kwarg::new("required", "bool", "False makes the report advisory."),
            ],
        },
        Function {
            name: "session",
            lane: Lane::Common,
            purpose: "Declare a durable agent conversation. Tasks that share one run serially \
                      under one agent config, across dependency order and loop iterations.",
            positional: Some("name"),
            kwargs: vec![
                Kwarg::new(
                    "name",
                    "str",
                    "Session identity, referenced by `session =`.",
                ),
                Kwarg::new(
                    "harness",
                    "str",
                    "Default harness for tasks in the session.",
                ),
                Kwarg::new("model", "str", "Default model for tasks in the session."),
                Kwarg::new("effort", "str", "Default effort for tasks in the session."),
            ],
        },
        Function {
            name: "param",
            lane: Lane::Common,
            purpose: "Read a launch parameter. The `params` block must come before every \
                      statement but `calls`, and a source that declares one compiles per run. A supplied \
                      value may reach a prompt, with `+` and inside a region marked as external \
                      input, or a skill argument; `str()`, `%`, `.format()`, and string methods \
                      on it are refused, as is a value carrying the marker text. A command or \
                      evaluate task reads it from `params` in the inputs JSON at \
                      `CRUCIBLE_INPUTS_FILE` instead of its command line. A json or file \
                      parameter binds a call's parameter, or reaches an agent's prompt or a skill \
                      argument only inside the external-input markers: a json value as JSON, a \
                      file as its read-only copy under `inputs/params/<name>/`.",
            positional: Some("name"),
            kwargs: vec![],
        },
        Function {
            name: "prompt_file",
            lane: Lane::Common,
            purpose: "Embed a UTF-8 file below the pack directory. Absolute paths, `..`, \
                      symlinks, non-files, and oversized inputs are refused.",
            positional: Some("path"),
            kwargs: vec![],
        },
        Function {
            name: "schema_file",
            lane: Lane::Common,
            purpose: "Read a JSON Schema (draft 2020-12) below the pack directory, for a field \
                      type in `emits` or a file in `emits_files`. Its content, not its path, is \
                      compiled into the plan. Paths are confined as for `prompt_file`; a file \
                      that is not a valid 2020-12 schema, declares another `$schema`, or \
                      references a remote `$ref` is refused.",
            positional: Some("path"),
            kwargs: vec![],
        },
        Function {
            name: "workflow",
            lane: Lane::Common,
            purpose: "The source's final expression: the lane, the tasks that ship, and the \
                      result. A task constructed but not listed is a compile error.",
            positional: Some("tasks"),
            kwargs: vec![
                Kwarg::new(
                    "type",
                    "\"autoresearch\" | \"custom\" | \"playbook\"",
                    "The lane, which decides which constructors exist.",
                ),
                Kwarg::new("tasks", "list[task]", "Every task that ships."),
                Kwarg::new(
                    "defaults",
                    "task_defaults(...)",
                    "What each agent, skill, command, evaluate, and route task takes for an \
                     argument it does not set.",
                ),
                Kwarg::new(
                    "result",
                    "task",
                    "The task whose output is the workflow's result.",
                ),
                Kwarg::new(
                    "history_record",
                    "task",
                    "The task each run records for the later runs of its launch series: its \
                     status, and the fields it declares in `emits` when it passed. Not a mapped \
                     task; an epilogue task records even when the main graph failed. Playbooks \
                     only.",
                ),
            ],
        },
        Function {
            name: "propose",
            lane: Lane::Scored,
            purpose: "The loop's candidate-producing agent turn.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new(
                    "session",
                    "session | str",
                    "The conversation the turn belongs to.",
                ),
                Kwarg::new("depends_on", "list[task]", "Dependencies."),
            ],
        },
        Function {
            name: "apply",
            lane: Lane::Scored,
            purpose: "Make the candidate live through the configured world. A failure means \
                      unscoreable, not worse.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new("depends_on", "list[task]", "Dependencies."),
            ],
        },
        Function {
            name: "measure",
            lane: Lane::Scored,
            purpose: "Run the manifest's frozen judge as one opaque measurement task.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new("depends_on", "list[task]", "Dependencies."),
            ],
        },
        Function {
            name: "grade",
            lane: Lane::Scored,
            purpose: "Fold evaluation evidence into a measurement. Evidence includes tasks that \
                      failed or never ran, which is what the score source alone cannot see.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new("score", "task", "The task whose score the decision uses."),
                Kwarg::new(
                    "tiebreak",
                    "task",
                    "Secondary score that breaks primary-score ties.",
                ),
                Kwarg::new(
                    "evidence",
                    "list[task]",
                    "Tasks folded into the measurement.",
                ),
                Kwarg::new(
                    "join",
                    "\"all\" | \"passed\"",
                    "Which evidence must have passed.",
                ),
            ],
        },
        Function {
            name: "decide",
            lane: Lane::Scored,
            purpose: "Apply the engine's keep-or-discard rule to a measurement. An `autoresearch` \
                      workflow must end here.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new("measurement", "task", "The measurement being ruled on."),
                Kwarg::new(
                    "depends_on",
                    "list[task]",
                    "Dependencies, defaulting to the measurement.",
                ),
            ],
        },
        Function {
            name: "top_k",
            lane: Lane::Scored,
            purpose: "Engine-owned reducer: the best `k` dependency outputs by numeric score.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new("k", "int", "How many dependencies survive."),
                Kwarg::new("direction", "\"lower\" | \"higher\"", "Which score wins."),
                Kwarg::new("depends_on", "list[task]", "The candidates being reduced."),
                Kwarg::new("required", "bool", "False makes the reducer advisory."),
            ],
        },
        Function {
            name: "route",
            lane: Lane::Routed,
            purpose: "Engine-owned decision: answers typed questions about its dependencies' \
                      outputs and records one label per question, which other tasks branch on \
                      with `when`. Every label of a question some `when` refers to, \
                      `\"uncertain\"` included, must be listed by a `when` or by the question's \
                      `drop`.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new(
                    "questions",
                    "dict[str, question]",
                    "Question id to `noul()`, `choice()`, or `score()`. `gate.<id>` names one \
                     for `when`.",
                ),
                Kwarg::new(
                    "decider",
                    "model(...) | human(...) | output(task)",
                    "What answers the questions: a decision model, a person, or a dependency's \
                     output.",
                ),
                Kwarg::deprecated(
                    "min_confidence",
                    "number",
                    "decider = model(min_confidence = N)",
                ),
                Kwarg::deprecated("source", "task", "decider = output(task)"),
                Kwarg::deprecated("human", "bool", "decider = human()"),
                Kwarg::deprecated("review", "path", "decider = human(review = path)"),
                Kwarg::deprecated("timeout", "duration", "decider = human(timeout = duration)"),
                Kwarg::deprecated("files", "list[str]", "decider = model(files = [...])"),
                Kwarg::new(
                    "over",
                    blocks::OVER_TYPE,
                    "Decide once per item. A task mapped over the same list reads each item's \
                     answer with `when`; one mapped over another list, or not mapped, cannot.",
                ),
                max_fanout_kwarg(),
                keyed_kwarg(),
                Kwarg::new(
                    "depends_on",
                    "list[task]",
                    "Dependencies. Their outputs are the state the questions are asked about.",
                ),
                Kwarg::new("required", "bool", "False makes the route advisory."),
                Kwarg::new(
                    "join",
                    blocks::JOIN_TYPE,
                    "Which dependency outputs form the state, as on any task.",
                ),
                Kwarg::new("stage", "\"iteration\" | \"epilogue\"", "As on any task."),
                when_kwarg(),
                answers_kwarg(),
                otherwise_kwarg(),
            ],
        },
        Function {
            name: "call",
            lane: Lane::Routed,
            purpose: "Engine-owned dispatch of a target from `@crucible//calls`, as a run of its \
                      own, compiled against the pack's `calls.lock`. The call waits for the target \
                      run and \
                      settles as it ended; its output is the target's result and its files are \
                      the target's result files.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new(
                    "target",
                    "playbook(...) | github_workflow(...) | gitlab_pipeline(...)",
                    "The target, written here or bound to a top-level name.",
                ),
                Kwarg::new(
                    "params",
                    "dict[str, value]",
                    "The target's parameters, each bound to a literal, `param(name)`, \
                     `producer.field`, `producer.files[\"path\"]`, or in a mapped call `item()`. \
                     A producer is made a dependency. Every binding is checked against the \
                     lock's interface: an unknown name, an unbound required parameter, a \
                     field of another type, or a file to a non-file parameter is refused.",
                ),
                Kwarg::new(
                    "over",
                    blocks::OVER_TYPE,
                    format!(
                        "Dispatch one target run per item, at most {MAX_CALL_FANOUT}.",
                        MAX_CALL_FANOUT = crucible_contract::calls::MAX_CALL_FANOUT
                    ),
                ),
                max_fanout_kwarg(),
                Kwarg::new(
                    "budget",
                    "budget(cost = usd, wall_clock = duration)",
                    "The target run's own ceilings, in place of the controller's launch \
                     defaults. The caller's ceilings keep running while it waits.",
                ),
                Kwarg::new(
                    "depends_on",
                    "list[task]",
                    "Dependencies besides the producers its params read.",
                ),
                Kwarg::new("required", "bool", "False makes the call advisory."),
                Kwarg::new("join", blocks::JOIN_TYPE, "As on any task."),
                Kwarg::new("stage", "\"iteration\" | \"epilogue\"", "As on any task."),
                when_kwarg(),
                answers_kwarg(),
                otherwise_kwarg(),
            ],
        },
        Function {
            name: "watch",
            lane: Lane::Routed,
            purpose: "Engine-owned wait for the runs a commit started on a target's system, such \
                      as the Pipelines-as-Code PipelineRuns a push or pull request triggered. The \
                      target is a `tekton(...)` from `@crucible//calls`. The watch adds every run that appears within `appear`, passes once every \
                      matched run passed, fails as soon as one fails, and never cancels a run. Its \
                      output has `runs` and, per expected run, the results it declares.",
            positional: Some("name"),
            kwargs: vec![
                name_kwarg(),
                Kwarg::new(
                    "target",
                    "tekton(...)",
                    "The target, written here or bound to a top-level name.",
                ),
                Kwarg::new(
                    "commit",
                    "str",
                    "The full commit id, as a literal, `param(name)`, or `producer.field`.",
                ),
                Kwarg::new(
                    "timeout",
                    "duration",
                    "How long the watch waits in all before it fails.",
                ),
                Kwarg::new(
                    "appear",
                    "duration",
                    "How long runs may take to appear; 10m when unset.",
                ),
                Kwarg::new(
                    "depends_on",
                    "list[task]",
                    "Dependencies besides the producer its commit reads.",
                ),
                Kwarg::new("required", "bool", "False makes the watch advisory."),
                Kwarg::new("join", blocks::JOIN_TYPE, "As on any task."),
                Kwarg::new("stage", "\"iteration\" | \"epilogue\"", "As on any task."),
                when_kwarg(),
                answers_kwarg(),
                otherwise_kwarg(),
            ],
        },
        Function {
            name: "budget",
            lane: Lane::Routed,
            purpose: "A call's ceilings for its target run.",
            positional: None,
            kwargs: vec![
                Kwarg::new(
                    "cost",
                    "number",
                    "The target run's cost ceiling in dollars.",
                ),
                Kwarg::new(
                    "wall_clock",
                    "duration",
                    "The target run's wall-clock ceiling, such as `\"30m\"`.",
                ),
            ],
        },
        Function {
            name: "item",
            lane: Lane::Routed,
            purpose: "A mapped call's own item, as a value in `params`.",
            positional: None,
            kwargs: vec![],
        },
        Function {
            name: "model",
            lane: Lane::Routed,
            purpose: "A route decider: a decision model answers, through the broker's `decision` \
                      capability.",
            positional: None,
            kwargs: vec![
                Kwarg::new(
                    "min_confidence",
                    "number",
                    "An answer whose probability is below this, in (0, 1], is recorded as \
                     `\"uncertain\"`.",
                ),
                Kwarg::new(
                    "files",
                    "list[str]",
                    "Declared JSON files of dependencies the model reads, under `files` in its \
                     state, by dependency and path. Each must be declared by a dependency with a \
                     `schema_file(...)`.",
                ),
            ],
        },
        Function {
            name: "human",
            lane: Lane::Routed,
            purpose: "A route decider: a person allowed to approve the run answers, from the \
                      controller UI, after seeing the dependencies' declared outputs and files. \
                      Needs the `human` capability. Tasks that do not depend on the route keep \
                      running while it waits.",
            positional: None,
            kwargs: vec![
                Kwarg::new(
                    "review",
                    "path",
                    "A Markdown template in the pack, rendered over the evidence (`inputs`, \
                     `run`, `gated`) and shown above it. Every inserted value is escaped.",
                ),
                Kwarg::new(
                    "timeout",
                    "duration",
                    "How long the request stays open, from when it opens; the run's wall-clock \
                     ceiling by default. An unanswered request records every question as \
                     `\"uncertain\"`.",
                ),
            ],
        },
        Function {
            name: "output",
            lane: Lane::Routed,
            purpose: "A route decider: a dependency's output answers. It emits one declared label \
                      (or a boolean, for a noul) under each question id. Deterministic, free, and \
                      needs no capability. Any other value fails the route. When the dependency \
                      types its emits, each question's field must be typed with labels the \
                      question answers, or `\"boolean\"` for a noul.",
            positional: Some("task"),
            kwargs: vec![Kwarg::new(
                "task",
                "task",
                "The dependency whose output answers.",
            )],
        },
        Function {
            name: "noul",
            lane: Lane::Routed,
            purpose: "A yes/no question for `route()`. It answers `\"yes\"` or `\"no\"`.",
            positional: None,
            kwargs: vec![
                Kwarg::new("ask", "str", "What to decide."),
                Kwarg::new(
                    "drop",
                    "str | list[str]",
                    "Answers that deliberately lead nowhere, so no `when` has to list them.",
                ),
            ],
        },
        Function {
            name: "choice",
            lane: Lane::Routed,
            purpose: "A one-of-N question for `route()`.",
            positional: None,
            kwargs: vec![
                Kwarg::new("ask", "str", "What to decide."),
                Kwarg::new(
                    "options",
                    "list[str] | dict[str, str | None] | producer.field",
                    format!(
                        "At least two distinct identifier labels, optionally each with a \
                         description the model sees. `\"uncertain\"` is reserved. Or an unmapped \
                         dependency's field, read at each decision: the list itself, or, on a \
                         route with `over`, an object keyed by item holding each item's list. \
                         Each entry is a label or `{{\"value\": label, \"description\": str}}`; \
                         at most {MAX_DYNAMIC_OPTIONS}, a repeated label keeps its first entry, \
                         and fewer than two fails that decision. The answer records the options \
                         it chose among. Needs a `model(...)` decider."
                    ),
                ),
                Kwarg::new(
                    "multiple",
                    "bool",
                    "Take one or more labels. Only a route decided by `human(...)` asks it; a `when` runs \
                     if any listed label was chosen.",
                ),
                Kwarg::new(
                    "drop",
                    "str | list[str]",
                    "Answers that deliberately lead nowhere, so no `when` has to list them.",
                ),
            ],
        },
        Function {
            name: "pick",
            lane: Lane::Routed,
            purpose: "A question for a route decided by `human(...)` whose options are a list a \
                      dependency produced. The route's output holds the picked values under the \
                      question id, so `over = gate.question` fans out over them. No `when` \
                      routes on it.",
            positional: None,
            kwargs: vec![
                Kwarg::new("ask", "str", "What to pick."),
                Kwarg::new(
                    "source",
                    "producer.field",
                    "A list of strings in the output of a task the route depends on, read when \
                     the route opens its request.",
                ),
                Kwarg::new(
                    "multiple",
                    "bool",
                    "Take one or more values rather than one.",
                ),
            ],
        },
        Function {
            name: "score",
            lane: Lane::Routed,
            purpose: "An ordinal question for `route()`. It answers its most probable level, the \
                      lowest on a tie, and records a score in [0, 1]: the expected level \
                      position over the normalized distribution, 0 for the lowest level and 1 \
                      for the highest. A `source` answers one level label, scored by its \
                      position, and `\"uncertain\"` records no score.",
            positional: None,
            kwargs: vec![
                Kwarg::new("ask", "str", "What to decide."),
                Kwarg::new(
                    "levels",
                    "list[str] | dict[str, str | None]",
                    "At least two distinct identifier labels, lowest first in the order written, \
                     optionally each with a description the model sees. `\"uncertain\"` is \
                     reserved.",
                ),
                Kwarg::new(
                    "drop",
                    "str | list[str]",
                    "Answers that deliberately lead nowhere, so no `when` has to list them.",
                ),
            ],
        },
        Function {
            name: "optional",
            lane: Lane::Routed,
            purpose: "Mark an entry of `depends_on` that may settle `not_taken`. Under \
                      `join = \"all\"` the task dispatches past it as though it passed, and its \
                      inputs carry no entry for it; one that failed or was blocked still blocks. \
                      Refused under another join, on a dependency that can never settle \
                      `not_taken`, and on a task the reviewer revises.",
            positional: Some("task"),
            kwargs: vec![],
        },
        Function {
            name: "default_autoresearch",
            lane: Lane::Scored,
            purpose: "Expand the built-in propose/apply/measure/decide loop into visible nodes, \
                      plus the tasks passed to it.",
            positional: Some("extra_tasks"),
            kwargs: vec![],
        },
    ];
    all.extend(blocks::functions());
    all
}

/// A name the engine reads or writes for itself, and what it means there.
pub struct Reserved {
    pub name: &'static str,
    pub ty: String,
    pub purpose: &'static str,
}

impl Reserved {
    fn new(name: &'static str, ty: impl Into<String>, purpose: &'static str) -> Self {
        Reserved {
            name,
            ty: ty.into(),
            purpose,
        }
    }
}

/// The tokens the engine acts on in a task's own `status` field, as a union type.
fn declared_status_type() -> String {
    DeclaredStatus::ALL
        .iter()
        .map(|s| format!("\"{}\"", s.as_str()))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Fields the engine reads out of a task's own JSON output.
pub fn reserved_result_fields() -> Vec<Reserved> {
    vec![
        Reserved::new(
            "status",
            declared_status_type(),
            "`\"fail\"` or `\"skipped\"` settles the task that way, whatever its exit status, \
             `pass` or threshold. `\"pass\"` cannot pass a task that exited nonzero or did not \
             pass its grade. Any other value is ignored.",
        ),
        Reserved::new(
            crate::plan::ir::NOTE_FIELD,
            "str",
            "Why the task failed or was skipped, recorded as its note when it is a non-blank \
             string: after the exit status in place of the stderr tail when a command exits \
             nonzero, before the threshold and log handles when an evaluation does not pass, and \
             in place of the default note when `status` is `\"fail\"` or `\"skipped\"`. The \
             control plane shows it as a parked run's reason. Read only from a result that fails \
             or skips.",
        ),
        Reserved::new(
            crate::plan::ir::COMPLETE_FIELD,
            "bool",
            "`true` on a passing main-graph `command` or `evaluate` task of a playbook ends the \
             run early and valid: nothing else in the main graph dispatches, undispatched tasks \
             stay unsettled, and epilogue tasks still run. The shutdown outcome is `complete`. \
             Any other task's `true` is refused on its row and the run continues. A task may not \
             list it in `emits`.",
        ),
        Reserved::new(
            crate::plan::ir::REASON_FIELD,
            "str",
            "Why the run completed early, recorded with the shutdown. A task may not list it in \
             `emits`.",
        ),
    ]
}

/// Keys the engine writes into a task's inputs. None of them is ever wrapped in a settled
/// join's per-dependency entry.
pub fn reserved_inputs() -> Vec<Reserved> {
    vec![
        Reserved::new(
            HISTORY_INPUT,
            "object",
            "Earlier terminal runs of the launch series, as `{\"records\": [record], \
             \"dropped\": int}`, oldest first by end time, at most the task's `history` depth. \
             Each record is `{\"run\", \"started_at\", \"ended_at\", \"outcome\", \
             \"verdict\", \"revision\", \"link\", \"entry\": {\"task\", \"status\", \
             \"output\"}}`. `dropped` counts records the operator's size limit removed from the \
             oldest end. In a task that declares `history` only; an agent reads it as marked \
             external input.",
        ),
        Reserved::new(
            ITEM_INPUT,
            "str",
            "This mapped instance's key, one per item of the list `over` names.",
        ),
        Reserved::new(
            KEPT_INPUT,
            "object",
            "The kept candidate, in an epilogue task only.",
        ),
        Reserved::new(
            OUTCOME_INPUT,
            "object",
            "How a graph ended and what each of its tasks settled as, as `{\"exit\": str, \
             \"tasks\": {name: {\"status\", \"note\", \"output\", \"files\"}}}`, in an epilogue \
             task, and in a task directly in a block's catch or ensure, where it also carries the \
             body's `status`: each entry is what a `finished` join receives, \
             `per_instance` included for a mapped task. `files` says whether that task's declared \
             files, passing or failing, are staged under `inputs/<name>/`.",
        ),
        Reserved::new(
            PARAMS_INPUT,
            "object",
            "Every declared parameter's bound value under its name, in its declared type, and \
             `{}` where the source declares none, in a command or evaluate task only.",
        ),
        Reserved::new(
            REVISION_INPUT,
            "object",
            "The verdict that sent this task back, as `{\"round\": int, \"max_rounds\": int, \
             \"reviewer\": str, \"review\": {\"status\", \"note\", \"output\", \"files\"}}`, \
             from the second round of a revise loop on.",
        ),
    ]
}

/// The dialect's authoring surface, read off the dialect the compiler actually installs.
fn dialect_sentence() -> String {
    let dialect = crate::plan::starlark::dialect();
    let mut allowed = vec!["assignments", "`if`", "`for`", "comprehensions"];
    if dialect.enable_def {
        allowed.push("`def`");
    }
    if dialect.enable_lambda {
        allowed.push("`lambda`");
    }
    if dialect.enable_load {
        allowed.push("`load()`");
    }
    format!(
        "The dialect is Starlark with {}{}. Every one of them runs at compile time: the compiled \
         plan is a static graph, so a loop in the source unrolls into tasks rather than becoming \
         a cycle.",
        allowed.join(", "),
        if dialect.enable_top_level_stmt {
            ", at the top level or inside a `def`"
        } else {
            ""
        }
    )
}

/// A pipe ends a table cell, including inside a code span, so a union type has to escape it.
pub(crate) fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

pub fn method_functions() -> Vec<Function> {
    vec![
        Function {
            name: "output.each",
            lane: Lane::Common,
            purpose: "Map over this declared output field, with the same bounds and IR as each(field, max = ...).",
            positional: None,
            kwargs: vec![Kwarg::new(
                "max",
                "int | None",
                "Maximum fan-out; the same bound accepted by each().",
            )],
        },
        Function {
            name: "task.optional",
            lane: Lane::Routed,
            purpose: "Mark this dependency optional under an all join. Declared fields and route questions named optional take precedence; use optional(task) in that case.",
            positional: None,
            kwargs: vec![],
        },
    ]
}

pub fn namespaced_functions() -> Vec<Function> {
    crate::plan::starlark::namespaces::ALIASES
        .iter()
        .filter_map(|alias| {
            if crate::plan::starlark::params::constructor_type(alias.name).is_some() {
                return Some(Function {
                    name: alias.name,
                    lane: Lane::Common,
                    purpose: "Declare a parameter in the leading params dictionary. All options must be literals; the declaration is read without executing source.",
                    positional: (alias.name == "param.Enum").then_some("choices"),
                    kwargs: crate::plan::starlark::params::FIELDS.iter().filter(|field| **field != "type").map(|field| Kwarg::new(field, "literal", "The corresponding parameter declaration constraint.")).collect(),
                });
            }
            if alias.namespace == "condition" {
                return Some(Function {
                    name: alias.name, lane: Lane::Routed,
                    purpose: "Combine 2 to 32 predicates. All requires every operand; Any requires one. Dependencies and join policy still apply. Use explicit selections instead of otherwise inside a compound.",
                    positional: Some("conditions..."), kwargs: vec![],
                });
            }
            if alias.name == "report.Slack" {
                return Some(Function {
                    name: "report.Slack",
                    lane: Lane::Common,
                    purpose: "Select the operator-configured Slack destination. Takes no credentials, channels, or payload arguments.",
                    positional: None,
                    kwargs: vec![],
                });
            }
            let mut function = functions()
                .into_iter()
                .find(|function| function.name == alias.target.function())?;
            function.name = alias.name;
            if let Some(lane) = alias.target.workflow_type() {
                function.kwargs.retain(|kwarg| kwarg.name != "type");
                function.purpose = match lane {
                    crate::plan::workflow::WorkflowType::Playbook => "Declare a playbook: one pass through the graph, with no judge.",
                    crate::plan::workflow::WorkflowType::Autoresearch => "Declare an autoresearch graph with a candidate, application, measurement, and decision.",
                    crate::plan::workflow::WorkflowType::Custom => "Declare an arbitrary graph that requires custom-workflow capability admission.",
                };
            }
            Some(function)
        })
        .collect()
}

/// The published reference page.
pub fn markdown() -> String {
    let mut out = String::new();
    out.push_str("# Workflow DSL reference\n\n");
    out.push_str(
        "<!-- Generated by `crucible plan dsl-reference`. Edit the table in \
         `crucible/src/plan/starlark/reference.rs`, not this file. -->\n\n",
    );
    out.push_str(&dialect_sentence());
    out.push_str("\n\n## Editions\n\nEdition 3 requires the namespaced surface, value methods, typed report destinations, and imported call helpers. Flat constructors and deprecated keyword aliases are available only in editions 1 and 2. `task.Each(items, max = N)`, `task.Optional(value)`, and `task.Repeat(times = N)` preserve literal lists, field collisions, opaque receivers, and repeated fan-out. The tables below document all supported editions; deprecated argument rows apply only to editions 1 and 2.\n\nUse `crucible plan migrate --file workflow.star --manifest crucible.toml --edition 3 --write` to migrate an Edition 1 or 2 pack after canonical-IR verification. Without `--write`, it previews changes; `--check` fails when changes remain. Edition 1 migrates directly with a warning that undeclared host environment variables will no longer be inherited; declare needed variables in `[workflow].env`, `[judge].env`, or `[world].env`. Pinned libraries retain their own source editions and are never rewritten.\n");
    out.push_str("\n\n## Namespaced constructors\n\nThese names work in existing editions and preserve the compiled graph and lane restrictions. `route.Model`, `route.Human`, `route.Output`, and the question constructors take the same arguments as their flat forms. `workflow.Playbook`, `workflow.Autoresearch`, and `workflow.Custom` select the lane before evaluation, accept tasks positionally or by name plus the remaining workflow options, and reject an explicit `type` argument. Legacy `route(...)` and `workflow(...)` calls remain available in editions 1 and 2. `crucible plan migrate --file workflow.star --namespaces --write` adopts them after verifying canonical IR equality. Local bindings of either constructor or namespace and dynamic workflow declarations are left unchanged. The manifest edition is unchanged.\n\n| Namespaced form | Flat form | Availability |\n| --- | --- | --- |\n");
    for alias in crate::plan::starlark::namespaces::ALIASES {
        let flat = match alias.target.workflow_type() {
            Some(lane) => format!(
                "workflow(type = {:?}, ...)",
                crate::plan::starlark::namespaces::workflow_name(lane)
            ),
            None if alias.name == "report.Slack" => "{\"kind\": \"slack\"}".to_owned(),
            None if alias.namespace == "param" => "literal parameter declaration".to_owned(),
            None if alias.namespace == "condition" => "—".to_owned(),
            None => alias.target.function().to_owned(),
        };
        out.push_str(&format!(
            "| `{}` | `{flat}` | {:?} |\n",
            alias.name, alias.lane
        ));
    }

    out.push_str(
        "\n\n`prompt_file()`, `schema_file()`, and `load()` are the only file access, all confined \
         below the pack directory or a library it vendors (`@name//path`), and a loaded module cannot re-export what it loaded. The surface has no \
         processes, network access, clock, or randomness.\n\n\
         For what the engine does with the compiled graph, see [Work graphs](./work-graphs.md); \
         for the normative rules, see the [implementation contract](./crucible-contract.md).\n\n",
    );

    out.push_str("## Parameters, conditions, and inferred playbooks\n\nA leading `params` dictionary accepts `param.String`, `param.Int`, `param.Number`, `param.Bool`, `param.StringList`, `param.Json`, `param.File`, and `param.Enum`. These declarations are read without evaluating source and require literal options. For example: `params = {\"attempts\": param.Int(default = 3, min = 1, max = 10), \"mode\": param.Enum([\"quick\", \"thorough\"], default = \"quick\")}`. Dictionary declarations remain supported with identical schemas and bindings. Read a bound value with `pack.param(\"attempts\")`.\n\n`condition.All(a.ready, b.ready)` requires every predicate; `condition.Any(a.ready, b.ready)` requires one. They accept 2 to 32 operands and may nest within 64 total nodes and depth 8. Every source becomes a dependency, and normal joins still apply: `Any` does not bypass a failed `all`-join dependency. Failed or absent sources contribute false. Use explicit answer selections inside compounds; `otherwise()` is refused there. Route label coverage still applies to every leaf, without asserting exhaustive coverage of every combination of independent questions.\n\n`workflow.Playbook(result = final)` infers `final` and its transitive dependencies in construction order. It retains complete blocks, including their cleanup. Disconnected constructed tasks remain errors. Use an explicit `tasks` list for independent reports or cleanup, `task.Others()`, or repeated names in separate scopes. Other workflow lanes still require their task lists.\n\n");
    out.push_str("## Report destinations and call helpers\n\nUse `destination = report.Slack()` to select the operator-configured Slack sink. It takes no arguments and grants no endpoint, channel, credential, or payload authority. Legacy `report(...)` calls and `{\"kind\": \"slack\"}` destinations remain valid in editions 1 and 2.\n\nLoad `Budget` and `Item` from `@crucible//calls`: `load(\"@crucible//calls\", \"Budget\", \"Item\")`. Use `Budget(cost = 2, wall_clock = \"30m\")` for call budgets and `Item()` for a mapped call parameter. Both support import aliases and keep the flat helpers' validation and routed-lane restrictions. Flat `budget()` and `item()` remain available in editions 1 and 2.\n\nNamespace migration also adopts simple Slack destination dictionaries and imports these helpers under unbound names. It preserves comments, skips locally overridden helpers, and leaves commented or extended destination dictionaries unchanged. Every verified rewrite must preserve canonical IR.\n\n");

    out.push_str("## Value methods\n\n`producer.items.each(max = 4)` is equivalent to `each(producer.items, max = 4)`. The receiver must be a declared list output (including a route pick or block export); literal lists use `task.Each([...], max = 4)` in edition 3. `branch.optional()` is equivalent to `optional(branch)` in playbook and custom lanes. Both methods take only named options, preserve all existing bounds and join checks, and produce the same IR as the flat helpers.\n\nDeclared output fields, block result/export fields, and route question names take precedence over methods. If a task declares `optional`, use `task.Optional(task)` in edition 3 or `optional(task)` in earlier editions to mark the dependency; `task.optional` remains its output. An output named `each` remains readable and supports `task.each.each(max = 4)`. The existing `files` reservation is unchanged.\n\n`crucible plan migrate --file workflow.star --namespaces --write` also adopts these methods when the receiver and collision safety can be proven. Ambiguous bindings, dynamic output declarations, argument spreads, literal lists, and string task names retain the flat form. The rewrite must preserve canonical IR.\n\n");
    for method in method_functions() {
        out.push_str(&format!(
            "### `{}()`\n\n{}\n\n",
            method.name, method.purpose
        ));
        if !method.kwargs.is_empty() {
            out.push_str("| Argument | Type | Purpose |\n| --- | --- | --- |\n");
            for kwarg in method.kwargs {
                out.push_str(&format!(
                    "| `{}` | `{}` | {} |\n",
                    cell(kwarg.name),
                    cell(kwarg.ty),
                    cell(&kwarg.purpose)
                ));
            }
            out.push('\n');
        }
    }

    for (lane, heading, blurb) in [
        (
            Lane::Common,
            "Every lane",
            "Available in every workflow type, playbooks included.",
        ),
        (
            Lane::Scored,
            "Scored lanes only",
            "Available to `type = \"autoresearch\"` and `type = \"custom\"`. A playbook does not \
             have these in scope at all, so naming one is an unknown-name error and a \
             did-you-mean never offers one.",
        ),
        (
            Lane::Playbook,
            "Playbooks only",
            "Available to `type = \"playbook\"` alone.",
        ),
        (
            Lane::Routed,
            "Playbook and custom lanes only",
            "Available to `type = \"playbook\"` and `type = \"custom\"`. An autoresearch \
             workflow keeps or discards on a frozen measure, so it has neither these nor `when`.",
        ),
    ] {
        out.push_str(&format!("## {heading}\n\n{blurb}\n\n"));
        for function in functions().iter().filter(|f| f.lane == lane) {
            out.push_str(&format!(
                "### `{}()`\n\n{}\n\n",
                function.name, function.purpose
            ));
            if let Some(positional) = function.positional {
                out.push_str(&format!(
                    "Takes one positional argument, `{positional}`.\n\n"
                ));
            }
            if function.kwargs.is_empty() {
                continue;
            }
            out.push_str("| Argument | Type | Purpose |\n| --- | --- | --- |\n");
            for kwarg in &function.kwargs {
                out.push_str(&format!(
                    "| `{}` | `{}` | {} |\n",
                    cell(kwarg.name),
                    cell(kwarg.ty),
                    cell(&kwarg.purpose)
                ));
            }
            out.push('\n');
        }
    }

    modules::markdown(&mut out);

    out.push_str(
        "## Reserved fields\n\nNames the engine reads and writes for itself. They are not \
         constructor arguments; they appear in a task's own JSON output and in the inputs it \
         receives.\n\n",
    );
    for (heading, blurb, rows) in [
        (
            "A task's own JSON output",
            "Read out of the object the task returns.",
            reserved_result_fields(),
        ),
        (
            "Inputs the engine writes",
            "Present alongside the dependency entries, never wrapped in one.",
            reserved_inputs(),
        ),
    ] {
        out.push_str(&format!("### {heading}\n\n{blurb}\n\n"));
        out.push_str("| Field | Type | Meaning |\n| --- | --- | --- |\n");
        for row in rows {
            out.push_str(&format!(
                "| `{}` | `{}` | {} |\n",
                cell(row.name),
                cell(&row.ty),
                cell(row.purpose)
            ));
        }
        out.push('\n');
    }
    out
}

/// The same surface as data, for tooling that generates or validates a workflow source.
pub fn json() -> serde_json::Value {
    serde_json::json!({
        "editions": [1, 2, 3],
        "methods": method_functions().iter().map(|method| serde_json::json!({
            "name": method.name, "purpose": method.purpose, "lane": match method.lane { Lane::Common => "common", Lane::Routed => "routed", Lane::Scored => "scored", Lane::Playbook => "playbook" },
            "kwargs": method.kwargs.iter().map(|kwarg| serde_json::json!({"name": kwarg.name, "type": kwarg.ty})).collect::<Vec<_>>(),
            "editions": [1, 2, 3],
            "collision_policy": "declared fields and route questions take precedence; task.Optional(value) is available in every edition",
        })).collect::<Vec<_>>(),
        "aliases": crate::plan::starlark::namespaces::ALIASES.iter().map(|alias| serde_json::json!({
            "editions": [1, 2, 3],
            "name": alias.name, "namespace": alias.namespace, "member": alias.member, "function": alias.target.function(), "workflow_type": alias.target.workflow_type().map(crate::plan::starlark::namespaces::workflow_name),
        })).collect::<Vec<_>>(),
        "functions": functions()
            .into_iter()
            .chain(namespaced_functions())
            .map(|function| serde_json::json!({
                "name": function.name,
                "editions": if function.name.contains('.') { vec![1, 2, 3] } else { vec![1, 2] },
                "lane": match function.lane {
                    Lane::Common => "common",
                    Lane::Scored => "scored",
                    Lane::Routed => "routed",
                    Lane::Playbook => "playbook",
                },
                "purpose": function.purpose,
                "positional": function.positional,
                "kwargs": function.kwargs
                    .iter()
                    .map(|kwarg| serde_json::json!({
                        "name": kwarg.name,
                        "editions": if function.name.contains('.') && kwarg.replaced_by.is_none() { vec![1, 2, 3] } else { vec![1, 2] },
                        "type": kwarg.ty,
                        "purpose": kwarg.purpose,
                        "replaced_by": kwarg.replaced_by,
                    }))
                    .collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>(),
        "reserved_result_fields": reserved_rows(reserved_result_fields()),
        "reserved_inputs": reserved_rows(reserved_inputs()),
    })
}

fn reserved_rows(rows: Vec<Reserved>) -> serde_json::Value {
    rows.iter()
        .map(|row| {
            serde_json::json!({
                "name": row.name,
                "type": row.ty,
                "purpose": row.purpose,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::plan::attempt::DeclaredStatus;
    use crate::plan::starlark::reference::functions;
    use crate::plan::starlark::{dsl_functions, known_kwargs, lane_globals, replacement};
    use crate::plan::workflow::WorkflowType;
    use crucible_contract::session::TaskStatus;

    /// The reference is the global surface, per lane, in both directions: a constructor the
    /// evaluator registers but the table omits is undocumented, and one the table names but the
    /// evaluator does not register is a ghost nobody can call.
    #[test]
    fn documented_functions_match_the_registered_globals() {
        for lane in [
            WorkflowType::Autoresearch,
            WorkflowType::Custom,
            WorkflowType::Playbook,
        ] {
            let documented: BTreeSet<&str> = functions()
                .iter()
                .filter(|function| function.lane.includes(lane))
                .map(|function| function.name)
                .collect();
            let callable: BTreeSet<&str> = dsl_functions(lane).into_iter().collect();
            assert_eq!(documented, callable, "lane {lane:?}");

            let registered: BTreeSet<String> = lane_globals(lane)
                .names()
                .map(|name| name.as_str().to_owned())
                .collect();
            for function in &documented {
                assert!(
                    registered.contains(*function),
                    "{function} is documented but not registered for {lane:?}"
                );
            }
        }
    }

    /// The reference's arguments are the arguments the constructors take. A positional-only
    /// constructor documents no keyword arguments, which is what its empty table says.
    #[test]
    fn documented_kwargs_match_known_kwargs() {
        for function in functions() {
            let documented: BTreeSet<&str> =
                function.kwargs.iter().map(|kwarg| kwarg.name).collect();
            let known: BTreeSet<&str> = known_kwargs(function.name).iter().copied().collect();
            assert_eq!(documented, known, "{}()", function.name);
        }
    }

    #[test]
    fn deprecated_kwargs_match_the_compilers_warnings() {
        for function in functions() {
            for kwarg in &function.kwargs {
                assert_eq!(
                    kwarg.replaced_by,
                    replacement(function.name, kwarg.name).map(|(_, replacement)| replacement),
                    "{}({})",
                    function.name,
                    kwarg.name
                );
            }
        }
    }

    /// A union type (`"any" | "all"`) carries the character that ends a table cell. Every row
    /// the page renders has to survive as three cells regardless.
    #[test]
    fn every_rendered_table_row_has_three_cells() {
        for line in super::markdown().lines() {
            if !line.starts_with('|') {
                continue;
            }
            let separators = line
                .char_indices()
                .filter(|(i, c)| *c == '|' && (*i == 0 || !line[..*i].ends_with('\\')))
                .count();
            assert_eq!(separators, 4, "{line}");
        }
    }

    /// The reserved-fields table is the engine's own vocabulary, not prose beside it: the status
    /// tokens are the ones the engine acts on, and the input names are the constants it writes.
    #[test]
    fn the_reserved_fields_table_names_the_engines_own_constants() {
        let results = super::reserved_result_fields();
        assert_eq!(
            results.iter().map(|row| row.name).collect::<Vec<_>>(),
            ["status", crate::plan::ir::NOTE_FIELD]
                .into_iter()
                .chain(crate::plan::ir::RESERVED_OUTPUTS)
                .collect::<Vec<_>>(),
            "the table documents a field no engine code reads"
        );
        for declared in DeclaredStatus::ALL {
            assert!(
                results[0]
                    .ty
                    .contains(&format!("\"{}\"", declared.as_str())),
                "{} is acted on but undocumented: {}",
                declared.as_str(),
                results[0].ty
            );
            assert_eq!(
                declared.as_str().parse::<TaskStatus>().map(|s| s.as_str()),
                Ok(declared.as_str()),
                "a declared status has no terminal status to settle as"
            );
        }

        assert_eq!(
            super::reserved_inputs()
                .iter()
                .map(|row| row.name)
                .collect::<Vec<_>>(),
            crate::plan::ir::RESERVED_INPUTS,
            "an input the engine writes is undocumented, or a documented one is invented"
        );
    }

    /// The page carries the tables, not just the tables' source.
    #[test]
    fn the_rendered_page_documents_every_reserved_name() {
        let page = super::markdown();
        for row in super::reserved_result_fields()
            .iter()
            .chain(super::reserved_inputs().iter())
        {
            assert!(
                page.contains(&format!("| `{}` |", row.name)),
                "{} is missing from the page",
                row.name
            );
        }
    }

    #[test]
    fn tooling_metadata_identifies_the_editions_of_functions_and_arguments() {
        let metadata = crate::plan::starlark::reference::json();
        let functions = metadata["functions"].as_array().unwrap();
        let function = |name| {
            functions
                .iter()
                .find(|function| function["name"] == name)
                .unwrap()
        };
        assert_eq!(function("command")["editions"], serde_json::json!([1, 2]));
        assert_eq!(
            function("task.Command")["editions"],
            serde_json::json!([1, 2, 3])
        );
        let arguments = function("task.Command")["kwargs"].as_array().unwrap();
        assert_eq!(
            arguments
                .iter()
                .find(|argument| argument["name"] == "max_rounds")
                .unwrap()["editions"],
            serde_json::json!([1, 2])
        );
        assert_eq!(
            arguments
                .iter()
                .find(|argument| argument["name"] == "run")
                .unwrap()["editions"],
            serde_json::json!([1, 2, 3])
        );
    }
}
