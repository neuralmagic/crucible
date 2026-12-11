//! The rules every task is checked against in the scope it is declared in.

use std::collections::BTreeSet;

use crucible_contract::emits::FieldType;

use crate::plan::ir::block::{check_block, declared};
use crate::plan::ir::error::PlanError;
use crate::plan::ir::limits::MAX_RETRY;
use crate::plan::ir::over::Over;
use crate::plan::ir::scope::{Scope, check_placement};
use crate::plan::ir::{
    Decider, Declared, EngineOp, Join, MAX_FANOUT_CEILING, MAX_REPAIR_CEILING, MAX_ROUNDS_CEILING,
    RESERVED_INPUTS, RESERVED_OUTPUTS, Stage, Task, TaskKind, TaskName,
};

pub(crate) fn check_task(t: &Task, scope: &Scope<'_, '_>) -> Result<(), PlanError> {
    let path = scope.path(t);
    let task = || path.clone();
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
    if t.join == Join::Finished {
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
    crate::plan::ir::check_route::check_route(t, scope)?;
    crate::plan::ir::check_route::check_when(t, scope)?;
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
    match (&t.over, t.max_fanout) {
        (None, None) => {}
        (None, Some(_)) => return Err(PlanError::FanoutWithoutOver { task: task() }),
        (Some(Over::Ref(reference)), None) => {
            return Err(PlanError::OverWithoutFanout {
                task: task(),
                reference: reference.to_string(),
            });
        }
        (Some(Over::Ref(reference)), Some(width)) => {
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
            if width == 0 || width > MAX_FANOUT_CEILING {
                return Err(PlanError::FanoutOutOfRange {
                    task: task(),
                    got: width,
                });
            }
            if let Some(session) = &t.session {
                return Err(PlanError::OverWithSession {
                    task: task(),
                    reference: reference.to_string(),
                    session: session.clone(),
                });
            }
        }
        (Some(over), width) => {
            if let Some(width) = width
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
            if let (Some(width), Some(items)) = (width, over.given_len())
                && items > width as usize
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
        }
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
    if let Some(retry) = t.retry
        && retry > MAX_RETRY
    {
        return Err(PlanError::RetryOutOfRange {
            task: task(),
            got: retry,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::plan::ir::error::PlanError;
    use crate::plan::ir::limits::MAX_RETRY;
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
    fn retry_is_bounded_by_the_engine_ceiling() {
        for retry in [0, MAX_RETRY] {
            plan(json!([with(command("a", &[]), json!({ "retry": retry }))]))
                .validate()
                .unwrap();
        }
        assert_eq!(
            refused(json!([with(
                command("a", &[]),
                json!({"retry": MAX_RETRY + 1})
            )])),
            PlanError::RetryOutOfRange {
                task: "a".into(),
                got: MAX_RETRY + 1,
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
