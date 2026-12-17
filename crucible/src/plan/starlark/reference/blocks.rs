//! Reference entries for fan-out, blocks, and loops.

use crate::plan::ir::{MAX_FANOUT_CEILING, OUTCOME_INPUT};
use crate::plan::starlark::reference::{Function, Kwarg};

pub(crate) const JOIN_TYPE: &str = "\"all\" | \"passed\" | \"settled\"";

pub(crate) const OVER_TYPE: &str = "each(...) | list[str] | repeat(N) | producer.field";

pub(crate) fn functions() -> Vec<Function> {
    vec![
        Function {
            name: "each",
            purpose: "A fan-out for `over`: the items to map over and how wide it may get.",
            positional: Some("list"),
            kwargs: vec![
                Kwarg::new(
                    "list",
                    "producer.field | list[str]",
                    "A list field a dependency emits, or the items themselves as a literal list \
                     or a list parameter. Each item is one instance's key. A given list's items \
                     must be distinct, non-empty, and free of `[` and `]`.",
                ),
                Kwarg::new(
                    "max",
                    "int",
                    format!(
                        "Optional instance cap, from 1 to the engine's ceiling of \
                         {MAX_FANOUT_CEILING}. A longer emitted list fails the task; a longer \
                         given list is refused."
                    ),
                ),
            ],
        },
        Function {
            name: "repeat",
            purpose: "A fan-out for `over` whose items are `\"1\"` through `\"N\"`.",
            positional: Some("times"),
            kwargs: vec![Kwarg::new("times", "int", "N, a positive integer.")],
        },
        Function {
            name: "block",
            purpose: "A task that runs lists of tasks as a scope of its own: once, once per item \
                      with `over`, or round after round with `loop`. A task in a block depends \
                      on tasks of its own list or on the block's dependencies; a task outside \
                      depends on the block, never on a task inside it, and reads the block's \
                      result as `block.field`. Every task in every list counts toward the \
                      128-task limit.",
            positional: Some("name"),
            kwargs: vec![
                Kwarg::new("name", "str", "Block identity, unique within its scope."),
                Kwarg::new(
                    "tasks",
                    "list[task]",
                    "The body. A required task that fails stops the body and fails the block.",
                ),
                Kwarg::new(
                    "catch",
                    "list[task]",
                    format!(
                        "Tasks that run after the body failed, with how it settled under \
                         `{OUTCOME_INPUT}`. A passing catch does not recover the block."
                    ),
                ),
                Kwarg::new(
                    "ensure",
                    "list[task]",
                    format!(
                        "Tasks that run after the body and any catch, however they settled, with \
                         `{OUTCOME_INPUT}`. The place for cleanup: a task here that cannot spend \
                         still runs, under the ensure grace, after the wall-clock ceiling."
                    ),
                ),
                Kwarg::new(
                    "result",
                    "task",
                    "A task in the body whose output and files are the block's, so other tasks \
                     read `block.field`. A loop's are those of its last round.",
                ),
                Kwarg::new(
                    "exports",
                    "dict[str, task.field]",
                    "Typed fields from unmapped body tasks, exposed under these names. Choose exports or result. Missing or non-passing sources fail the block; files require result.",
                ),
                Kwarg::new(
                    "loop",
                    "loop(again = task.field, ...)",
                    "Run the body round after round while `again` holds. Not with `over`.",
                ),
                Kwarg::new(
                    "depends_on",
                    "list[task | optional(task)]",
                    "Dependencies. A task in the block may name one of them as its own.",
                ),
                Kwarg::new(
                    "when",
                    "task.field | task.field.any_of(...) | question.any_of(...)",
                    "Run only when the field or answer holds; otherwise the block and everything \
                     in it settles `not_taken`.",
                ),
                Kwarg::new(
                    "over",
                    OVER_TYPE,
                    "Run the body once per item, each item a frame of its own.",
                ),
                Kwarg::deprecated("max_fanout", "int", "over = each(producer.field, max = N)"),
                Kwarg::new(
                    "keyed",
                    "list[producer.field]",
                    "Object fields of unmapped dependencies, keyed by item, as on a task.",
                ),
                Kwarg::new(
                    "required",
                    "bool",
                    "False makes the block advisory in its enclosing list.",
                ),
                Kwarg::new(
                    "isolated",
                    "bool",
                    "Run every task in the block, at any depth, in a disposable worktree.",
                ),
                Kwarg::new(
                    "worktree",
                    "bool",
                    "Run each execution of the block (each item's, when mapped) in one private \
                     worktree kept until it settles. Its tasks see one another's edits and \
                     commits, with the workspace's remotes; executions run apart and may overlap. \
                     Only declared files leave it.",
                ),
                Kwarg::new("join", JOIN_TYPE, "As on any task."),
            ],
        },
        Function {
            name: "loop",
            purpose: "A block's loop. Round 1 runs when the block dispatches; after a round \
                      passes, the next begins while `again` holds and neither bound is spent. \
                      From round 2 every task in the loop reads the block's output from the round \
                      before under `prev`, and every round under `round`. A loop that ends on a \
                      bound is not a failure.",
            positional: Some("again"),
            kwargs: vec![
                Kwarg::new(
                    "again",
                    "task.field | task.field.any_of(...)",
                    "A field of a task in the body, read after each round: true for a bare \
                     boolean field, or one of the listed values.",
                ),
                Kwarg::new("rounds", "int", "The most rounds that may begin. Optional."),
                Kwarg::new(
                    "duration",
                    "str",
                    "How long after round 1 began a round may still begin, as `90m` or `8h`. A \
                     round in flight is never cut short. Optional.",
                ),
            ],
        },
    ]
}
