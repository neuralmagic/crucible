//! Conditions over route answers and dependency fields, with bounded boolean composition.

use std::fmt;

use crucible_contract::decision::{Answer, Label, QuestionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::plan::ir::types::{OutputField, TaskName, When};

/// A condition on one field of a task's output: true, or equal to one of the listed values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldPredicate {
    pub task: TaskName,
    pub field: OutputField,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub is: Vec<PredValue>,
}

/// One value a [`FieldPredicate`] accepts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PredValue {
    Bool(bool),
    Text(String),
}

impl PredValue {
    fn matches(&self, value: &Value) -> bool {
        match (self, value) {
            (PredValue::Bool(want), Value::Bool(got)) => want == got,
            (PredValue::Text(want), Value::String(got)) => want == got,
            _ => false,
        }
    }
}

impl fmt::Display for PredValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PredValue::Bool(b) => write!(f, "{b}"),
            PredValue::Text(s) => f.write_str(s),
        }
    }
}

impl FieldPredicate {
    pub fn holds(&self, output: Option<&Value>) -> bool {
        let Some(value) = output.and_then(|o| o.get(&self.field.0)) else {
            return false;
        };
        if self.is.is_empty() {
            return value == &Value::Bool(true);
        }
        self.is.iter().any(|want| want.matches(value))
    }
}

impl fmt::Display for FieldPredicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.task, self.field.0)?;
        if !self.is.is_empty() {
            let values: Vec<String> = self.is.iter().map(ToString::to_string).collect();
            write!(f, " in {}", values.join("|"))?;
        }
        Ok(())
    }
}

/// A condition over route answers or dependency output fields.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "PredicateRepr")]
pub enum Predicate {
    Route(When),
    Field(FieldPredicate),
    All(Vec<Predicate>),
    Any(Vec<Predicate>),
}

impl Predicate {
    pub fn task(&self) -> Option<&TaskName> {
        match self {
            Predicate::Route(when) => Some(&when.task),
            Predicate::Field(field) => Some(&field.task),
            Predicate::All(_) | Predicate::Any(_) => None,
        }
    }

    pub fn route(&self) -> Option<&When> {
        match self {
            Predicate::Route(when) => Some(when),
            Predicate::Field(_) | Predicate::All(_) | Predicate::Any(_) => None,
        }
    }

    pub fn route_mut(&mut self) -> Option<&mut When> {
        match self {
            Predicate::Route(when) => Some(when),
            Predicate::Field(_) | Predicate::All(_) | Predicate::Any(_) => None,
        }
    }

    pub fn source_noun(&self) -> &'static str {
        match self {
            Predicate::Route(_) => "route",
            Predicate::Field(_) => "task",
            Predicate::All(_) | Predicate::Any(_) => "condition",
        }
    }

    pub fn renamed(&self, name: &impl Fn(&TaskName) -> TaskName) -> Self {
        match self {
            Self::Route(when) => Self::Route(When {
                task: name(&when.task),
                ..when.clone()
            }),
            Self::Field(field) => Self::Field(FieldPredicate {
                task: name(&field.task),
                ..field.clone()
            }),
            Self::All(parts) => Self::All(parts.iter().map(|p| p.renamed(name)).collect()),
            Self::Any(parts) => Self::Any(parts.iter().map(|p| p.renamed(name)).collect()),
        }
    }

    pub fn leaves(&self) -> Vec<&Predicate> {
        match self {
            Self::All(parts) | Self::Any(parts) => parts.iter().flat_map(Self::leaves).collect(),
            leaf => vec![leaf],
        }
    }

    pub fn shape(&self) -> Result<(usize, usize), PredicateError> {
        match self {
            Self::All(parts) | Self::Any(parts) => {
                if !(2..=32).contains(&parts.len()) {
                    return Err(PredicateError::Arity { count: parts.len() });
                }
                let mut nodes = 1;
                let mut depth = 1;
                for part in parts {
                    let (count, levels) = part.shape()?;
                    nodes += count;
                    depth = depth.max(levels + 1);
                    if nodes > 64 || depth > 8 {
                        return Err(PredicateError::Bound { nodes, depth });
                    }
                }
                Ok((nodes, depth))
            }
            _ => Ok((1, 1)),
        }
    }

    pub fn unmet<'a>(
        &self,
        read: &mut impl FnMut(&TaskName) -> Option<&'a Value>,
    ) -> Option<String> {
        match self {
            Predicate::Route(when) => {
                let source = &when.task;
                let answer = read(source)
                    .and_then(|o| o.get(when.question.as_str()))
                    .and_then(|a| serde_json::from_value::<Answer>(a.clone()).ok());
                (!answer.as_ref().is_some_and(|a| when.admitted_by(a))).then(|| {
                    format!(
                        "{source}.{} resolved to {}",
                        when.question,
                        chosen_labels(answer.as_ref())
                    )
                })
            }
            Predicate::Field(field) => {
                let source = &field.task;
                let output = read(source);
                (!field.holds(output)).then(|| {
                    let value = output
                        .and_then(|o| o.get(&field.field.0))
                        .map_or_else(|| "absent".to_owned(), ToString::to_string);
                    format!("{source}.{} is {value}", field.field.0)
                })
            }
            Predicate::All(parts) => parts.iter().find_map(|part| part.unmet(read)),
            Predicate::Any(parts) => {
                let mut notes = Vec::new();
                for part in parts {
                    notes.push(part.unmet(read)?);
                }
                Some(notes.join("; "))
            }
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PredicateError {
    #[error("compound condition has {count} operands; expected 2 to 32")]
    Arity { count: usize },
    #[error(
        "compound condition has {nodes} nodes and depth {depth}; maximum is 64 nodes and depth 8"
    )]
    Bound { nodes: usize, depth: usize },
}

/// The labels a recorded answer chose, for a condition-unmet note.
pub fn chosen_labels(answer: Option<&Answer>) -> String {
    match answer {
        Some(a) if a.labels.is_empty() => a.label.to_string(),
        Some(a) => a
            .labels
            .iter()
            .map(Label::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        None => "nothing".to_owned(),
    }
}

impl From<When> for Predicate {
    fn from(when: When) -> Self {
        Predicate::Route(when)
    }
}

impl fmt::Display for Predicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Predicate::Route(when) => when.fmt(f),
            Predicate::Field(field) => field.fmt(f),
            Predicate::All(parts) | Predicate::Any(parts) => {
                let name = if matches!(self, Self::All(_)) {
                    "all"
                } else {
                    "any"
                };
                write!(f, "{name}(")?;
                for (index, part) in parts.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    part.fmt(f)?;
                }
                f.write_str(")")
            }
        }
    }
}

impl Serialize for Predicate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Predicate::Route(when) => when.serialize(serializer),
            Predicate::Field(field) => field.serialize(serializer),
            Predicate::All(parts) | Predicate::Any(parts) => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(
                    if matches!(self, Self::All(_)) {
                        "all"
                    } else {
                        "any"
                    },
                    parts,
                )?;
                map.end()
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PredicateRepr {
    task: Option<TaskName>,
    all: Option<Vec<Predicate>>,
    any: Option<Vec<Predicate>>,
    #[serde(default)]
    question: Option<QuestionId>,
    #[serde(default)]
    field: Option<OutputField>,
    #[serde(default)]
    is: Option<Vec<PredValue>>,
    #[serde(default)]
    any_option: bool,
}

impl TryFrom<PredicateRepr> for Predicate {
    type Error = String;

    fn try_from(repr: PredicateRepr) -> Result<Self, Self::Error> {
        if repr.all.is_some() || repr.any.is_some() {
            if repr.task.is_some()
                || repr.question.is_some()
                || repr.field.is_some()
                || repr.is.is_some()
                || repr.any_option
            {
                return Err("compound condition cannot also declare task, question, field, is, or any_option".to_owned());
            }
            let predicate = match (repr.all, repr.any) {
                (Some(parts), None) => Self::All(parts),
                (None, Some(parts)) => Self::Any(parts),
                _ => {
                    return Err(
                        "compound condition must declare exactly one of all or any".to_owned()
                    );
                }
            };
            predicate.shape().map_err(|e| e.to_string())?;
            return Ok(predicate);
        }
        let task = repr.task.ok_or_else(|| "missing field `task`".to_owned())?;
        match (repr.question, repr.field) {
            (Some(_), Some(_)) => Err(format!(
                "when on {:?} names both a question and a field; a when reads one",
                task.0
            )),
            (None, None) => Err(format!(
                "when on {:?} names neither a question nor a field",
                task.0
            )),
            (Some(question), None) => {
                let is = repr
                    .is
                    .ok_or_else(|| "missing field `is`".to_string())?
                    .into_iter()
                    .map(|value| match value {
                        PredValue::Text(label) => Label::new(&label).map_err(|e| e.to_string()),
                        PredValue::Bool(b) => Err(format!(
                            "when on {}.{question} lists {b}; a route's answers are labels",
                            task
                        )),
                    })
                    .collect::<Result<Vec<Label>, String>>()?;
                Ok(Predicate::Route(When {
                    task,
                    question,
                    is,
                    any_option: repr.any_option,
                }))
            }
            (None, Some(field)) => {
                if repr.any_option {
                    return Err(format!(
                        "when on {}.{} sets any_option, which applies to a route's question only",
                        task, field.0
                    ));
                }
                Ok(Predicate::Field(FieldPredicate {
                    task,
                    field,
                    is: repr.is.unwrap_or_default(),
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crucible_contract::decision::{Label, QuestionId};
    use serde_json::json;

    use crate::plan::ir::predicate::{FieldPredicate, PredValue, Predicate};
    use crate::plan::ir::{OutputField, When};

    fn route() -> When {
        When {
            task: "gate".into(),
            question: QuestionId::new("area").unwrap(),
            is: vec![Label::new("frontend").unwrap()],
            any_option: false,
        }
    }

    fn field(is: Vec<PredValue>) -> FieldPredicate {
        FieldPredicate {
            task: "decide".into(),
            field: OutputField("go".into()),
            is,
        }
    }

    #[test]
    fn both_forms_round_trip_through_json_and_toml() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Holder {
            when: Predicate,
        }
        let any = When {
            any_option: true,
            ..route()
        };
        for when in [
            Predicate::Route(route()),
            Predicate::Route(any),
            Predicate::Field(field(Vec::new())),
            Predicate::Field(field(vec![
                PredValue::Text("a".into()),
                PredValue::Bool(false),
            ])),
        ] {
            let json = serde_json::to_string(&when).unwrap();
            if let Predicate::Route(inner) = &when {
                assert_eq!(json, serde_json::to_string(inner).unwrap());
            }
            assert_eq!(serde_json::from_str::<Predicate>(&json).unwrap(), when);
            let toml = toml::to_string(&Holder { when: when.clone() }).unwrap();
            assert_eq!(
                toml::from_str::<Holder>(&toml).unwrap().when,
                when,
                "{toml}"
            );
        }
        assert_eq!(
            serde_json::to_value(Predicate::Field(field(Vec::new()))).unwrap(),
            json!({"task": "decide", "field": "go"})
        );
    }

    #[test]
    fn malformed_predicates_are_refused() {
        for (raw, needle) in [
            (
                json!({"task": "gate", "question": "area", "field": "go", "is": ["a"]}),
                "both",
            ),
            (json!({"task": "gate", "is": ["a"]}), "neither"),
            (json!({"task": "gate", "question": "area"}), "`is`"),
            (
                json!({"task": "gate", "question": "area", "is": [true]}),
                "labels",
            ),
            (
                json!({"task": "gate", "question": "area", "is": ["Not A Label"]}),
                "",
            ),
            (
                json!({"task": "decide", "field": "go", "any_option": true}),
                "any_option",
            ),
        ] {
            let err = serde_json::from_value::<Predicate>(raw)
                .unwrap_err()
                .to_string();
            assert!(err.contains(needle), "{err}");
        }
    }

    #[test]
    fn field_predicate_holds_only_on_matching_typed_values() {
        let truthy = field(Vec::new());
        assert!(truthy.holds(Some(&json!({"go": true}))));
        assert!(!truthy.holds(None));
        for out in [
            json!({"go": false}),
            json!({"go": "true"}),
            json!({"go": 1}),
            json!({"other": true}),
        ] {
            assert!(!truthy.holds(Some(&out)), "{out}");
        }
        let valued = field(vec![PredValue::Text("fast".into()), PredValue::Bool(false)]);
        assert!(valued.holds(Some(&json!({"go": "fast"}))));
        assert!(valued.holds(Some(&json!({"go": false}))));
        for out in [
            json!({"go": "slow"}),
            json!({"go": true}),
            json!({"go": "false"}),
            json!({"go": null}),
            json!({}),
        ] {
            assert!(!valued.holds(Some(&out)), "{out}");
        }
        assert_eq!(truthy.to_string(), "decide.go");
        assert_eq!(valued.to_string(), "decide.go in fast|false");
    }

    #[test]
    fn unmet_says_what_the_source_resolved_to() {
        let answer =
            |label: &str| json!({"area": {"label": label, "confidence": 0.9, "probabilities": {}}});
        let unmet = |predicate: &Predicate, output: Option<&serde_json::Value>, source: &str| {
            predicate
                .renamed(&|_| crate::plan::ir::TaskName(source.to_owned()))
                .unmet(&mut |_| output)
        };
        let gate = Predicate::Route(route());
        assert_eq!(unmet(&gate, Some(&answer("frontend")), "gate"), None);
        assert_eq!(
            unmet(&gate, Some(&answer("scheduler")), "gate[k]").as_deref(),
            Some("gate[k].area resolved to scheduler")
        );
        assert_eq!(
            unmet(&gate, None, "gate").as_deref(),
            Some("gate.area resolved to nothing")
        );
        assert_eq!(gate.source_noun(), "route");
        let decide = Predicate::Field(field(Vec::new()));
        assert_eq!(unmet(&decide, Some(&json!({"go": true})), "decide"), None);
        assert_eq!(
            unmet(&decide, Some(&json!({"go": false})), "decide").as_deref(),
            Some("decide.go is false")
        );
        assert_eq!(
            unmet(&decide, Some(&json!({})), "decide").as_deref(),
            Some("decide.go is absent")
        );
        assert_eq!(decide.source_noun(), "task");
    }
    #[test]
    fn compound_conditions_round_trip_and_require_the_declared_boolean_operation() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Holder {
            when: Predicate,
        }
        let first = Predicate::Field(field(Vec::new()));
        let second = first.renamed(&|_| "other".into());
        let yes = json!({"go": true});
        let no = json!({"go": false});
        for predicate in [
            Predicate::All(vec![first.clone(), second.clone()]),
            Predicate::Any(vec![first.clone(), second.clone()]),
        ] {
            let json = serde_json::to_string(&predicate).unwrap();
            assert_eq!(serde_json::from_str::<Predicate>(&json).unwrap(), predicate);
            let toml = toml::to_string(&Holder {
                when: predicate.clone(),
            })
            .unwrap();
            assert_eq!(toml::from_str::<Holder>(&toml).unwrap().when, predicate);
            let expected = matches!(predicate, Predicate::Any(_));
            assert_eq!(
                predicate
                    .unmet(&mut |source| Some(if source.as_str() == "other" {
                        &no
                    } else {
                        &yes
                    }))
                    .is_none(),
                expected
            );
            assert!(predicate.unmet(&mut |_| None).is_some());
            assert!(predicate.unmet(&mut |_| Some(&yes)).is_none());
        }
    }

    #[test]
    fn compound_conditions_refuse_mixed_shapes_and_excessive_nesting() {
        for value in [
            json!({"all": []}),
            json!({"any": [{"task":"a", "field":"go"}]}),
            json!({"all": [], "any": []}),
            json!({"all": [], "task": "a"}),
            json!({"task": "a", "field": "go", "al": []}),
        ] {
            assert!(serde_json::from_value::<Predicate>(value).is_err());
        }
        let leaf = json!({"task":"a", "field":"go"});
        let mut value = leaf.clone();
        for _ in 0..8 {
            value = json!({"all": [value, leaf.clone()]});
        }
        assert!(
            serde_json::from_value::<Predicate>(value)
                .unwrap_err()
                .to_string()
                .contains("depth")
        );
    }
}
