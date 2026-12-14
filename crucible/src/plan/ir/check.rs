//! The rules every task is checked against in the scope it is declared in.

use std::collections::BTreeSet;

use crucible_contract::emits::FieldType;

use crate::plan::ir::block::declared;
use crate::plan::ir::check_route::{check_field_predicate, check_route, check_when};
use crate::plan::ir::error::PlanError;
use crate::plan::ir::over::Over;
use crate::plan::ir::scope::{Scope, check_placement};
use crate::plan::ir::task::{Block, Task, TaskKind};
use crate::plan::ir::types::{
    Decider, Declared, EngineOp, Join, MAX_FANOUT_CEILING, MAX_REPAIR_CEILING, MAX_ROUNDS_CEILING,
    NEEDS_ANY, RESERVED_INPUTS, RESERVED_OUTPUTS, Stage, TaskName,
};

fn check_block(t: &Task, block: &Block, scope: &Scope<'_, '_>) -> Result<(), PlanError> {
    let task = || scope.path(t);
    if let Some((field, _)) = [
        ("emits", !t.emits.is_empty()),
        ("session", t.session.is_some()),
        ("needs", t.needs != NEEDS_ANY),
        ("emits_files", !t.emits_files.is_empty()),
        ("timeout", t.timeout.is_some()),
        ("revise", t.revise.is_some()),
        ("history", t.history.is_some()),
        ("repair", t.repair > 0),
        ("stage", t.stage != Stage::Iteration),
    ]
    .into_iter()
    .find(|(_, set)| *set)
    {
        return Err(PlanError::BlockField {
            task: task(),
            field,
        });
    }
    if block.looping.is_some() && t.over.is_some() {
        return Err(PlanError::BlockLoopAndOver { task: task() });
    }
    if block.task.is_empty() {
        return Err(PlanError::BlockWithoutBody { task: task() });
    }
    if let Some(result) = &block.result
        && !block.task.iter().any(|b| &b.name == result)
    {
        return Err(PlanError::ResultNotInBody {
            task: task(),
            result: result.0.clone(),
        });
    }
    if block.result.is_some() && !block.exports.is_empty() {
        return Err(PlanError::BlockExport {
            task: task(),
            field: "exports".into(),
            reason: "choose result or exports, not both".into(),
        });
    }
    for (field, reference) in &block.exports {
        let refuse = |reason: &str| PlanError::BlockExport {
            task: task(),
            field: field.0.clone(),
            reason: reason.into(),
        };
        if field.0.is_empty()
            || field.0.len() > 64
            || !field
                .0
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
            || RESERVED_OUTPUTS.contains(&field.0.as_str())
        {
            return Err(refuse(
                "use a non-reserved output field of at most 64 letters, digits, or underscores",
            ));
        }
        let Some(producer) = block.task.iter().find(|t| t.name == reference.task) else {
            return Err(refuse(&format!(
                "{} is not a task in the body",
                reference.task
            )));
        };
        if producer.over.is_some() {
            return Err(refuse(&format!(
                "{reference} is mapped; export a field from an unmapped task"
            )));
        }
        if !matches!(
            producer.output_field(&reference.field.0),
            Some(Declared::Typed(_))
        ) {
            return Err(refuse(&format!(
                "{reference} must declare a typed output field"
            )));
        }
    }
    if let Some(looping) = &block.looping {
        let again = &looping.again;
        let Some(target) = block.task.iter().find(|b| b.name == again.task) else {
            return Err(PlanError::AgainNotInBody {
                task: task(),
                again: again.task.0.clone(),
            });
        };
        if target.over.is_some() {
            return Err(PlanError::AgainMapped {
                task: task(),
                again: again.task.0.clone(),
            });
        }
        let target_path = format!("{}/{}", task(), target.name);
        check_field_predicate(&task(), again, target, &target_path)?;
    }
    Ok(())
}

pub(crate) fn check_task(t: &Task, scope: &Scope<'_, '_>) -> Result<(), PlanError> {
    let path = scope.path(t);
    let task = || path.clone();
    if t.execution.is_some()
        && !matches!(t.task, TaskKind::Command { .. } | TaskKind::Evaluate { .. })
    {
        return Err(PlanError::ExecutionKind {
            task: task(),
            kind: t.task.label(),
        });
    }
    if let TaskKind::Block(block) = &t.task {
        check_block(t, block, scope)?;
    }
    check_placement(t, scope)?;
    let mut seen = BTreeSet::new();
    for d in &t.depends_on {
        if d == &t.name {
            return Err(PlanError::SelfDependency { task: task() });
        }
        let Some(found) = scope.lookup(d) else {
            return Err(scope.misplaced(task(), d));
        };
        if !seen.insert(d) {
            return Err(PlanError::RepeatedDependency {
                task: task(),
                dependency: d.0.clone(),
            });
        }
        if RESERVED_INPUTS.contains(&d.0.as_str()) {
            return Err(PlanError::ReservedDependencyName {
                task: task(),
                dependency: d.0.clone(),
            });
        }
        let dependency_stage = found.task.stage;
        if dependency_stage != t.stage {
            return Err(PlanError::CrossStageDependency {
                task: task(),
                stage: t.stage,
                dependency: d.0.clone(),
                dependency_stage,
            });
        }
    }
    let mut optional = BTreeSet::new();
    for d in &t.optional {
        if !t.depends_on.contains(d) {
            return Err(PlanError::OptionalNotADependency {
                task: task(),
                dependency: d.0.clone(),
            });
        }
        if !optional.insert(d) {
            return Err(PlanError::RepeatedOptional {
                task: task(),
                dependency: d.0.clone(),
            });
        }
        if let Some(revise) = &t.revise
            && revise.tasks.contains(d)
        {
            return Err(PlanError::OptionalReviseTarget {
                task: task(),
                target: d.0.clone(),
            });
        }
    }
    if !t.optional.is_empty() && t.join != Join::All {
        return Err(PlanError::OptionalOutsideAllJoin {
            task: task(),
            join: t.join.as_str(),
        });
    }
    if let Some(depth) = t.history {
        if !(1..=crucible_contract::history::MAX_HISTORY_DEPTH).contains(&depth) {
            return Err(PlanError::HistoryDepthOutOfRange {
                task: task(),
                got: depth,
            });
        }
        if !matches!(
            t.task,
            TaskKind::Agent { .. } | TaskKind::Command { .. } | TaskKind::Evaluate { .. }
        ) {
            return Err(PlanError::HistoryOnUnsupportedTask {
                task: task(),
                kind: t.task.label(),
            });
        }
    }
    if let Some(field) = t
        .emits
        .names()
        .into_iter()
        .find(|field| RESERVED_OUTPUTS.contains(&field.as_str()))
    {
        return Err(PlanError::ReservedOutputField {
            task: task(),
            field,
        });
    }
    if t.join == Join::Passed && t.depends_on.is_empty() {
        return Err(PlanError::JoinPassedWithoutDependencies { task: task() });
    }
    if t.join == Join::Settled {
        if t.depends_on.is_empty() {
            return Err(PlanError::JoinSettledWithoutDependencies { task: task() });
        }
        if matches!(
            t.task,
            TaskKind::TopK { .. } | TaskKind::Report { .. } | TaskKind::Engine { .. }
        ) {
            return Err(PlanError::SettledJoinOnFixedContext {
                task: task(),
                kind: t.task.label(),
            });
        }
    }
    if t.required && t.join == Join::All {
        for d in &t.depends_on {
            if scope.find(d).is_some_and(|dependency| !dependency.required) {
                return Err(PlanError::AdvisoryGatesRequired {
                    task: task(),
                    dependency: d.0.clone(),
                });
            }
        }
    }
    if t.timeout.is_some()
        && !matches!(
            t.task,
            TaskKind::Agent { .. }
                | TaskKind::Command { .. }
                | TaskKind::Evaluate { .. }
                | TaskKind::Route {
                    decider: Decider::Human { .. },
                    ..
                }
        )
    {
        return Err(PlanError::TimeoutOnUntimedTask {
            task: task(),
            kind: t.task.label(),
        });
    }
    if let TaskKind::TopK { k, .. } = &t.task {
        if *k == 0 {
            return Err(PlanError::TopKZero { task: task() });
        }
        if t.depends_on.is_empty() {
            return Err(PlanError::TopKWithoutDependencies { task: task() });
        }
    }
    if let TaskKind::Evaluate {
        threshold,
        direction,
        ..
    } = &t.task
    {
        if threshold.is_some() != direction.is_some() {
            return Err(PlanError::ThresholdWithoutDirection { task: task() });
        }
        if threshold.is_some_and(|value| !value.is_finite()) {
            return Err(PlanError::NonFiniteThreshold { task: task() });
        }
    }
    if let TaskKind::Report {
        result,
        severity_field,
        ..
    } = &t.task
    {
        match (result, severity_field) {
            (None, Some(field)) => {
                return Err(PlanError::SeverityWithoutResult {
                    task: task(),
                    field: field.0.clone(),
                });
            }
            (None, None) => {}
            (Some(result), severity_field) => {
                let Some(selected) = scope.find(result) else {
                    return Err(PlanError::UnknownReportResult {
                        task: task(),
                        result: result.0.clone(),
                    });
                };
                if selected.stage == Stage::Epilogue {
                    return Err(PlanError::EpilogueReportResult {
                        task: task(),
                        result: result.0.clone(),
                    });
                }
                if let Some(field) = severity_field
                    && !selected.emits.names().contains(&field.0)
                {
                    return Err(PlanError::UndeclaredSeverityField {
                        task: task(),
                        result: result.0.clone(),
                        field: field.0.clone(),
                        declared: selected.emits.names(),
                    });
                }
            }
        }
    }
    if !t.inputs.is_legacy() {
        if !matches!(
            t.task,
            TaskKind::Agent { .. } | TaskKind::Command { .. } | TaskKind::Evaluate { .. }
        ) {
            return Err(PlanError::Input {
                task: task(),
                error: crate::plan::ir::inputs::InputError::Kind {
                    kind: t.task.label(),
                },
            });
        }
        for (name, reference) in t.inputs.bindings() {
            if !matches!(
                scope
                    .find(&reference.task)
                    .and_then(|producer| producer.output_field(&reference.field.0)),
                Some(Declared::Typed(_))
            ) {
                let declared = scope
                    .find(&reference.task)
                    .and_then(Task::effective_emits)
                    .map(|emits| emits.names())
                    .unwrap_or_default();
                let suggestion = crate::plan::diag::suggest(
                    &reference.field.0,
                    declared.iter().map(String::as_str),
                )
                .map(str::to_owned);
                return Err(PlanError::Input {
                    task: task(),
                    error: crate::plan::ir::inputs::InputError::Field {
                        declared,
                        suggestion,
                        name: name.as_str().to_owned(),
                        reference: Box::new(reference.clone()),
                    },
                });
            }
        }
    }
    check_route(t, scope)?;
    check_when(t, scope)?;
    if !t.emits.is_empty() {
        if matches!(
            t.task,
            TaskKind::TopK { .. } | TaskKind::Route { .. } | TaskKind::Engine { .. }
        ) {
            return Err(PlanError::EmitsOnEngineTask {
                task: task(),
                kind: t.task.label(),
            });
        }
        let mut fields = BTreeSet::new();
        for (field, ty) in t.emits.fields() {
            if field.0.is_empty()
                || field.0.len() > 64
                || !field
                    .0
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(PlanError::InvalidOutputField {
                    task: task(),
                    field: field.0.clone(),
                });
            }
            if !fields.insert(&field.0) {
                return Err(PlanError::DuplicateOutputField {
                    task: task(),
                    field: field.0.clone(),
                });
            }
            if let Some(ty) = ty {
                ty.validate().map_err(|error| PlanError::InvalidFieldType {
                    task: task(),
                    field: field.0.clone(),
                    error,
                })?;
            }
        }
    }
    // A declared emits that omits `score`, or types it as something other than a number,
    // where a score is read is a wiring bug worth failing before any spend.
    let score = |name: &TaskName| match scope.lookup(name) {
        Some(found) => declared(&task(), found.task, &found.path, "score"),
        None => Ok(Declared::Unchecked),
    };
    let not_numeric = |source: &TaskName, declared: &FieldType| PlanError::ScoreNotNumeric {
        task: task(),
        source_task: source.0.clone(),
        declared: declared.clone(),
    };
    if matches!(t.task, TaskKind::TopK { .. }) {
        for d in &t.depends_on {
            let fixed_without_score = scope.find(d).is_some_and(|dependency| {
                matches!(
                    dependency.task,
                    TaskKind::Engine {
                        op: EngineOp::Propose | EngineOp::Apply,
                        ..
                    }
                )
            });
            let declared = if fixed_without_score {
                Declared::Omitted
            } else {
                score(d)?
            };
            match declared {
                Declared::Omitted => {
                    return Err(PlanError::TopKSourceOmitsScore {
                        task: task(),
                        dependency: d.0.clone(),
                    });
                }
                Declared::Typed(declared) if !declared.is_numeric() => {
                    return Err(not_numeric(d, declared));
                }
                _ => {}
            }
        }
    }
    if let TaskKind::Engine {
        op: EngineOp::Grade,
        source,
        tiebreak,
    } = &t.task
    {
        for source in source.iter().chain(tiebreak) {
            match score(source)? {
                Declared::Omitted => {
                    return Err(PlanError::GradeSourceOmitsScore {
                        task: task(),
                        from: source.0.clone(),
                    });
                }
                Declared::Typed(declared) if !declared.is_numeric() => {
                    return Err(not_numeric(source, declared));
                }
                _ => {}
            }
        }
    }
    if let TaskKind::Evaluate {
        threshold: Some(_), ..
    } = &t.task
    {
        match t.emits.field("score") {
            Declared::Omitted => {
                return Err(PlanError::ThresholdedEvaluateOmitsScore { task: task() });
            }
            Declared::Typed(declared) if !declared.is_numeric() => {
                return Err(not_numeric(&t.name, declared));
            }
            _ => {}
        }
    }
    if let Some(session) = &t.session {
        if session.is_empty()
            || session.len() > 64
            || !session
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(PlanError::InvalidSessionName {
                task: task(),
                session: session.clone(),
            });
        }
        if !matches!(
            t.task,
            TaskKind::Agent { .. }
                | TaskKind::Engine {
                    op: EngineOp::Propose,
                    ..
                }
        ) {
            return Err(PlanError::SessionOnUnsupportedTask { task: task() });
        }
        if t.isolation.is_some() {
            return Err(PlanError::SessionWithIsolation {
                task: task(),
                session: session.clone(),
            });
        }
    }
    if let Some(over) = &t.over {
        if let Over::Ref(reference) = over {
            if !t.depends_on.contains(&reference.task) {
                return Err(PlanError::OverNotADependency {
                    task: task(),
                    reference: reference.to_string(),
                    producer: reference.task.0.clone(),
                });
            }
            let Some(producer) = scope.lookup(&reference.task) else {
                return Err(scope.misplaced(task(), &reference.task));
            };
            match declared(&task(), producer.task, &producer.path, &reference.field.0)? {
                Declared::Unchecked | Declared::Untyped => {}
                Declared::Typed(declared) if declared.is_list() => {
                    if let Some(why) = declared.item_refusal() {
                        return Err(PlanError::OverItemsNotStrings {
                            task: task(),
                            reference: reference.to_string(),
                            producer: reference.task.0.clone(),
                            declared: Box::new(declared.clone()),
                            why,
                        });
                    }
                }
                Declared::Omitted => {
                    return Err(PlanError::OverFieldOmitted {
                        task: task(),
                        reference: reference.to_string(),
                        producer: reference.task.0.clone(),
                        field: reference.field.0.clone(),
                    });
                }
                Declared::Typed(declared) => {
                    return Err(PlanError::OverNotAList {
                        task: task(),
                        reference: reference.to_string(),
                        producer: reference.task.0.clone(),
                        declared: declared.clone(),
                    });
                }
            }
        }
        if let Some(width) = t.max_fanout
            && (width == 0 || width > MAX_FANOUT_CEILING)
        {
            return Err(PlanError::FanoutOutOfRange {
                task: task(),
                got: width,
            });
        }
        if let Some(Err(error)) = over.given() {
            return Err(PlanError::OverItemsInvalid {
                task: task(),
                error,
            });
        }
        if let (Some(width), Some(items)) = (t.max_fanout, over.given_len())
            && usize::try_from(width).is_ok_and(|max| items > max)
        {
            return Err(PlanError::OverExceedsMaxFanout {
                task: task(),
                over: over.to_string(),
                items,
                max: width,
            });
        }
        if let Some(session) = &t.session {
            return Err(PlanError::OverWithSession {
                task: task(),
                reference: over.to_string(),
                session: session.clone(),
            });
        }
    } else if t.max_fanout.is_some() {
        return Err(PlanError::FanoutWithoutOver { task: task() });
    }
    if !t.keyed.is_empty() && t.over.is_none() {
        return Err(PlanError::KeyedWithoutOver { task: task() });
    }
    for reference in &t.keyed {
        let keyed = || reference.to_string();
        if !t.depends_on.contains(&reference.task) {
            return Err(PlanError::KeyedNotADependency {
                task: task(),
                reference: keyed(),
            });
        }
        let Some(producer) = scope.lookup(&reference.task) else {
            return Err(scope.misplaced(task(), &reference.task));
        };
        if producer.task.over.is_some() {
            return Err(PlanError::KeyedFromMapped {
                task: task(),
                reference: keyed(),
            });
        }
        match declared(&task(), producer.task, &producer.path, &reference.field.0)? {
            Declared::Untyped => {}
            Declared::Typed(declared) if declared.is_object() => {}
            Declared::Typed(declared) => {
                return Err(PlanError::KeyedNotObject {
                    task: task(),
                    reference: keyed(),
                    declared: Box::new(declared.clone()),
                });
            }
            Declared::Unchecked | Declared::Omitted => {
                return Err(PlanError::KeyedUndeclared {
                    task: task(),
                    reference: keyed(),
                    producer: reference.task.0.clone(),
                    field: reference.field.0.clone(),
                });
            }
        }
    }
    if t.repair > MAX_REPAIR_CEILING {
        return Err(PlanError::RepairOutOfRange {
            task: task(),
            got: t.repair,
        });
    }
    if t.repair > 0 && !matches!(t.task, TaskKind::Agent { .. }) {
        return Err(PlanError::RepairOnUnsupportedTask {
            task: task(),
            kind: t.task.label(),
        });
    }
    if let Some(revise) = &t.revise {
        if t.when.is_some() {
            return Err(PlanError::WhenOnReviewer { task: task() });
        }
        if !(2..=MAX_ROUNDS_CEILING).contains(&revise.max_rounds) {
            return Err(PlanError::RoundsOutOfRange {
                task: task(),
                got: revise.max_rounds,
            });
        }
        if revise.tasks.is_empty() {
            return Err(PlanError::ReviseNamesNoTask { task: task() });
        }
        for (i, target) in revise.tasks.iter().enumerate() {
            if revise.tasks[..i].contains(target) {
                return Err(PlanError::ReviseTargetRepeated {
                    task: task(),
                    target: target.0.clone(),
                });
            }
            if !scope.in_list(target) {
                return Err(if scope.lookup(target).is_some() {
                    PlanError::ReviseAcrossLists {
                        task: task(),
                        target: target.0.clone(),
                    }
                } else {
                    PlanError::ReviseUnknownTarget {
                        task: task(),
                        target: target.0.clone(),
                    }
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::plan::ir::error::PlanError;
    use crate::plan::ir::over::GivenItemError;
    use crate::plan::ir::scope::tests::{block, command, plan, refused, seed, with};

    #[test]
    fn a_given_list_or_a_count_maps_a_task_within_its_bound() {
        let over = |value, extra| with(with(command("each", &[]), json!({ "over": value })), extra);
        plan(json!([over(json!(["a", "b"]), json!({}))]))
            .validate()
            .unwrap();
        plan(json!([over(
            json!({"repeat": 3}),
            json!({"max_fanout": 3})
        )]))
        .validate()
        .unwrap();
        assert_eq!(
            refused(json!([over(json!(["a", "a"]), json!({}))])),
            PlanError::OverItemsInvalid {
                task: "each".into(),
                error: GivenItemError::Repeated { item: "a".into() },
            }
        );
        assert_eq!(
            refused(json!([over(
                json!(["a", "b", "c"]),
                json!({"max_fanout": 2})
            )])),
            PlanError::OverExceedsMaxFanout {
                task: "each".into(),
                over: "[a, b, c]".into(),
                items: 3,
                max: 2,
            }
        );
        assert_eq!(
            refused(json!([over(
                json!({"repeat": 4}),
                json!({"max_fanout": 3})
            )])),
            PlanError::OverExceedsMaxFanout {
                task: "each".into(),
                over: "repeat(4)".into(),
                items: 4,
                max: 3,
            }
        );
        assert_eq!(
            refused(json!([over(json!(["a"]), json!({"max_fanout": 0}))])),
            PlanError::FanoutOutOfRange {
                task: "each".into(),
                got: 0,
            }
        );
    }

    #[test]
    fn a_revise_loop_lies_in_one_list() {
        assert_eq!(
            refused(json!([
                seed(),
                block(
                    "search",
                    &["seed"],
                    json!([with(
                        command("check", &["seed"]),
                        json!({"revise": {"task": "seed", "max_rounds": 2}}),
                    )]),
                ),
            ])),
            PlanError::ReviseAcrossLists {
                task: "search/check".into(),
                target: "seed".into(),
            }
        );
    }
}
