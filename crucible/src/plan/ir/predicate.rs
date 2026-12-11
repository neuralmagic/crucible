//! Conditions on a task's run: a route's answer, or a field of a dependency's output.

use std::fmt;

use crucible_contract::decision::{Answer, Label, QuestionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::plan::ir::{OutputField, TaskName, When};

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

/// A task's `when`: a route's answer, or a field of a dependency's output.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "PredicateRepr")]
pub enum Predicate {
    Route(When),
    Field(FieldPredicate),
}

impl Predicate {
    pub fn task(&self) -> &TaskName {
        match self {
            Predicate::Route(when) => &when.task,
            Predicate::Field(field) => &field.task,
        }
    }

    pub fn route(&self) -> Option<&When> {
        match self {
            Predicate::Route(when) => Some(when),
            Predicate::Field(_) => None,
        }
    }

    pub fn route_mut(&mut self) -> Option<&mut When> {
        match self {
            Predicate::Route(when) => Some(when),
            Predicate::Field(_) => None,
        }
    }

    pub fn field(&self) -> Option<&FieldPredicate> {
        match self {
            Predicate::Route(_) => None,
            Predicate::Field(field) => Some(field),
        }
    }

    pub fn source_noun(&self) -> &'static str {
        match self {
            Predicate::Route(_) => "route",
            Predicate::Field(_) => "task",
        }
    }

    pub fn unmet(&self, output: Option<&Value>, source: &str) -> Option<String> {
        match self {
            Predicate::Route(when) => {
                let answer = output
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
            Predicate::Field(field) => (!field.holds(output)).then(|| {
                let value = output
                    .and_then(|o| o.get(&field.field.0))
                    .map_or_else(|| "absent".to_owned(), ToString::to_string);
                format!("{source}.{} is {value}", field.field.0)
            }),
        }
    }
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
        }
    }
}

impl Serialize for Predicate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Predicate::Route(when) => when.serialize(serializer),
            Predicate::Field(field) => field.serialize(serializer),
        }
    }
}

#[derive(Deserialize)]
struct PredicateRepr {
    task: TaskName,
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
        match (repr.question, repr.field) {
            (Some(_), Some(_)) => Err(format!(
                "when on {:?} names both a question and a field; a when reads one",
                repr.task.0
            )),
            (None, None) => Err(format!(
                "when on {:?} names neither a question nor a field",
                repr.task.0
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
                            repr.task
                        )),
                    })
                    .collect::<Result<Vec<Label>, String>>()?;
                Ok(Predicate::Route(When {
                    task: repr.task,
                    question,
                    is,
                    any_option: repr.any_option,
                }))
            }
            (None, Some(field)) => {
                if repr.any_option {
                    return Err(format!(
                        "when on {}.{} sets any_option, which applies to a route's question only",
                        repr.task, field.0
                    ));
                }
                Ok(Predicate::Field(FieldPredicate {
                    task: repr.task,
                    field,
                    is: repr.is.unwrap_or_default(),
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::ir::predicate::{FieldPredicate, PredValue, Predicate};
    use crate::plan::ir::{OutputField, When};
    use crucible_contract::decision::{Label, QuestionId};
    use serde_json::json;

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
    fn a_route_predicate_serializes_as_the_when_it_holds() {
        let when = route();
        assert_eq!(
            serde_json::to_string(&Predicate::Route(when.clone())).unwrap(),
            serde_json::to_string(&when).unwrap()
        );
        let any = When {
            any_option: true,
            ..route()
        };
        assert_eq!(
            serde_json::to_string(&Predicate::Route(any.clone())).unwrap(),
            serde_json::to_string(&any).unwrap()
        );
    }

    #[test]
    fn both_forms_round_trip_through_json_and_toml() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Holder {
            when: Predicate,
        }
        for when in [
            Predicate::Route(route()),
            Predicate::Route(When {
                any_option: true,
                ..route()
            }),
            Predicate::Field(field(Vec::new())),
            Predicate::Field(field(vec![
                PredValue::Text("a".into()),
                PredValue::Bool(false),
            ])),
        ] {
            let json = serde_json::to_string(&when).unwrap();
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
    fn a_predicate_naming_both_or_neither_form_does_not_parse() {
        let both = json!({"task": "gate", "question": "area", "field": "go", "is": ["a"]});
        let error = serde_json::from_value::<Predicate>(both).unwrap_err();
        assert!(error.to_string().contains("both"), "{error}");
        let neither = json!({"task": "gate", "is": ["a"]});
        let error = serde_json::from_value::<Predicate>(neither).unwrap_err();
        assert!(error.to_string().contains("neither"), "{error}");
    }

    #[test]
    fn a_route_predicate_needs_labels_and_takes_no_booleans() {
        let missing = json!({"task": "gate", "question": "area"});
        assert!(
            serde_json::from_value::<Predicate>(missing)
                .unwrap_err()
                .to_string()
                .contains("`is`")
        );
        let boolean = json!({"task": "gate", "question": "area", "is": [true]});
        assert!(serde_json::from_value::<Predicate>(boolean).is_err());
        let bad_label = json!({"task": "gate", "question": "area", "is": ["Not A Label"]});
        assert!(serde_json::from_value::<Predicate>(bad_label).is_err());
    }

    #[test]
    fn a_field_predicate_takes_no_any_option() {
        let any = json!({"task": "decide", "field": "go", "any_option": true});
        assert!(
            serde_json::from_value::<Predicate>(any)
                .unwrap_err()
                .to_string()
                .contains("any_option")
        );
    }

    #[test]
    fn a_field_predicate_without_values_holds_on_true_only() {
        let p = field(Vec::new());
        assert!(p.holds(Some(&json!({"go": true}))));
        for output in [
            json!({"go": false}),
            json!({"go": "true"}),
            json!({"go": 1}),
            json!({"other": true}),
        ] {
            assert!(!p.holds(Some(&output)), "{output}");
        }
        assert!(!p.holds(None));
    }

    #[test]
    fn a_field_predicate_with_values_holds_on_an_equal_value_of_the_same_type() {
        let p = field(vec![PredValue::Text("fast".into()), PredValue::Bool(false)]);
        assert!(p.holds(Some(&json!({"go": "fast"}))));
        assert!(p.holds(Some(&json!({"go": false}))));
        for output in [
            json!({"go": "slow"}),
            json!({"go": true}),
            json!({"go": "false"}),
            json!({"go": null}),
            json!({}),
        ] {
            assert!(!p.holds(Some(&output)), "{output}");
        }
    }

    #[test]
    fn display_writes_the_admitted_plan_form() {
        assert_eq!(field(Vec::new()).to_string(), "decide.go");
        assert_eq!(
            field(vec![PredValue::Text("a".into()), PredValue::Bool(true)]).to_string(),
            "decide.go in a|true"
        );
        assert_eq!(Predicate::Route(route()).to_string(), route().to_string());
        assert_eq!(Predicate::Route(route()).task().0, "gate");
        assert_eq!(Predicate::Field(field(Vec::new())).task().0, "decide");
    }

    #[test]
    fn unmet_says_what_the_source_resolved_to() {
        let answer =
            |label: &str| json!({"area": {"label": label, "confidence": 0.9, "probabilities": {}}});
        let gate = Predicate::Route(route());
        assert_eq!(gate.unmet(Some(&answer("frontend")), "gate"), None);
        assert_eq!(
            gate.unmet(Some(&answer("scheduler")), "gate[k]").as_deref(),
            Some("gate[k].area resolved to scheduler")
        );
        assert_eq!(
            gate.unmet(None, "gate").as_deref(),
            Some("gate.area resolved to nothing")
        );
        assert_eq!(gate.source_noun(), "route");
        let decide = Predicate::Field(field(Vec::new()));
        assert_eq!(decide.unmet(Some(&json!({"go": true})), "decide"), None);
        assert_eq!(
            decide
                .unmet(Some(&json!({"go": false})), "decide")
                .as_deref(),
            Some("decide.go is false")
        );
        assert_eq!(
            decide.unmet(Some(&json!({})), "decide").as_deref(),
            Some("decide.go is absent")
        );
        assert_eq!(decide.source_noun(), "task");
    }
}
