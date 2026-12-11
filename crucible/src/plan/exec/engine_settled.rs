//! The tasks the engine settles itself once dispatched: top_k reducers and output-decided routes.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::crucible::Direction;
use crate::plan::exec::TaskResult;
use crate::plan::ir::TaskName;
use crucible_contract::decision::{
    Answer, Decision, Label, NOUL_NO, NOUL_YES, Question, QuestionId,
};
use crucible_contract::session::TaskStatus;

/// The deterministic decider: read one declared label per question from `source`'s output.
pub(crate) fn decide_from_output(
    inputs: &BTreeMap<TaskName, Value>,
    questions: &BTreeMap<QuestionId, Question>,
    source: &TaskName,
) -> TaskResult {
    let fail = |note: String| TaskResult {
        status: TaskStatus::Fail,
        attempts: 1,
        cost_usd: 0.0,
        output: None,
        note: Some(note),
        fanout: None,
        blocked: None,
        transport: None,
        repairs: Vec::new(),
    };
    let Some(output) = inputs.get(source) else {
        return fail(format!("source {source} contributed no output"));
    };
    let mut decision = BTreeMap::new();
    for (id, question) in questions {
        let is_score = matches!(
            question.kind,
            crucible_contract::decision::QuestionKind::Score { .. }
        );
        let raw = match output.get(id.as_str()) {
            Some(Value::String(s)) => s.clone(),
            Some(other @ Value::Bool(_)) if is_score => {
                return fail(format!(
                    "{source}.{id} is {other}, not one of the score's level labels"
                ));
            }
            Some(Value::Bool(true)) => NOUL_YES.to_owned(),
            Some(Value::Bool(false)) => NOUL_NO.to_owned(),
            Some(other) => {
                return fail(format!(
                    "{source}.{id} is {other}, not a label string or boolean"
                ));
            }
            None => return fail(format!("{source} emitted no field {id:?}")),
        };
        let label = match Label::new(raw) {
            Ok(label) if question.resolves_to(&label) => label,
            Ok(label) => {
                return fail(format!(
                    "{source}.{id} is {label:?}, which the question does not declare"
                ));
            }
            Err(e) => return fail(format!("{source}.{id}: {e}")),
        };
        let probabilities = if label.is_uncertain() {
            BTreeMap::new()
        } else {
            BTreeMap::from([(label.clone(), 1.0)])
        };
        let confidence = if label.is_uncertain() { 0.0 } else { 1.0 };
        decision.insert(
            id.clone(),
            Answer {
                score: question.level_score(&label),
                label,
                confidence,
                probabilities,
                labels: Vec::new(),
                asked_as: None,
                options: Vec::new(),
            },
        );
    }
    match serde_json::to_value(Decision(decision)) {
        Ok(output) => TaskResult {
            status: TaskStatus::Pass,
            attempts: 1,
            cost_usd: 0.0,
            output: Some(output),
            note: None,
            fanout: None,
            blocked: None,
            transport: None,
            repairs: Vec::new(),
        },
        Err(e) => fail(format!("encoding the decision: {e}")),
    }
}

/// Engine-built-in fold: keep the k best inputs by their `score` field.
/// Output: `{"kept": [{"task": ..., "score": ...}, ...]}`, best first.
pub(crate) fn reduce_top_k(
    inputs: &BTreeMap<TaskName, Value>,
    k: u32,
    direction: Direction,
) -> TaskResult {
    let mut scored: Vec<(&TaskName, f64)> = Vec::with_capacity(inputs.len());
    for (name, v) in inputs {
        match v.get("score").and_then(Value::as_f64) {
            Some(s) if s.is_finite() => scored.push((name, s)),
            _ => {
                return TaskResult {
                    status: TaskStatus::Fail,
                    attempts: 1,
                    cost_usd: 0.0,
                    output: None,
                    note: Some(format!("input {name} has no finite numeric `score` field")),
                    fanout: None,
                    blocked: None,
                    transport: None,
                    repairs: Vec::new(),
                };
            }
        }
    }
    scored.sort_by(|a, b| match direction {
        Direction::Lower => a.1.total_cmp(&b.1),
        Direction::Higher => b.1.total_cmp(&a.1),
    });
    scored.truncate(k as usize);
    let kept: Vec<Value> = scored
        .iter()
        .map(|(n, s)| serde_json::json!({"task": n.0, "score": s}))
        .collect();
    TaskResult {
        status: TaskStatus::Pass,
        attempts: 1,
        cost_usd: 0.0,
        output: Some(serde_json::json!({ "kept": kept })),
        note: None,
        fanout: None,
        blocked: None,
        transport: None,
        repairs: Vec::new(),
    }
}
