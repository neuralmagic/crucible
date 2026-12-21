//! Which gated parameters a launch takes: the one rule the engine's binding, the controller's
//! launch validation, and the desktop launcher read.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What an `enabled_by` or `disabled_by` names: a bool parameter, spelled as its name, or a
/// string parameter and one of its choices, spelled as `{"<param>": "<value>"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Spelled", into = "Spelled")]
pub enum Condition {
    Switch(String),
    Choice { param: String, value: String },
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Spelled {
    Switch(String),
    Choice(BTreeMap<String, String>),
}

impl TryFrom<Spelled> for Condition {
    type Error = String;

    fn try_from(spelled: Spelled) -> Result<Self, String> {
        match spelled {
            Spelled::Switch(param) => Ok(Condition::Switch(param)),
            Spelled::Choice(entries) => {
                let count = entries.len();
                let mut entries = entries.into_iter();
                match (entries.next(), count) {
                    (Some((param, value)), 1) => Ok(Condition::Choice { param, value }),
                    _ => Err(format!(
                        "a gate table names exactly one parameter, not {count}"
                    )),
                }
            }
        }
    }
}

impl From<Condition> for Spelled {
    fn from(condition: Condition) -> Self {
        match condition {
            Condition::Switch(param) => Spelled::Switch(param),
            Condition::Choice { param, value } => Spelled::Choice(BTreeMap::from([(param, value)])),
        }
    }
}

impl Condition {
    /// The parameter whose value decides this condition.
    pub fn param(&self) -> &str {
        match self {
            Condition::Switch(param) | Condition::Choice { param, .. } => param,
        }
    }

    fn holds(&self, bound: &Value) -> bool {
        match self {
            Condition::Switch(_) => bound == &Value::Bool(true),
            Condition::Choice { value, .. } => bound.as_str() == Some(value),
        }
    }
}

impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Condition::Switch(param) => write!(f, "{param:?}"),
            Condition::Choice { param, value } => write!(f, "{{{param:?}: {value:?}}}"),
        }
    }
}

/// Whether a gate's condition must hold (`enabled_by`) or must not (`disabled_by`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sense {
    EnabledBy,
    DisabledBy,
}

impl Sense {
    pub const ALL: [Sense; 2] = [Sense::EnabledBy, Sense::DisabledBy];

    /// The declaration field that spells this sense.
    pub fn field(self) -> &'static str {
        match self {
            Sense::EnabledBy => "enabled_by",
            Sense::DisabledBy => "disabled_by",
        }
    }

    /// The params-schema key that carries this sense.
    pub fn schema_key(self) -> &'static str {
        match self {
            Sense::EnabledBy => "x-enabled-by",
            Sense::DisabledBy => "x-disabled-by",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    pub sense: Sense,
    pub condition: Condition,
}

impl Gate {
    /// The gate a params-schema property declares, if it declares one it can be read as.
    pub fn of_property(property: &Value) -> Option<Self> {
        Sense::ALL.into_iter().find_map(|sense| {
            let raw = property.get(sense.schema_key())?;
            Some(Gate {
                sense,
                condition: serde_json::from_value(raw.clone()).ok()?,
            })
        })
    }

    /// Whether this gate admits its parameter, given what the gate parameter binds. `None` is a
    /// gate parameter not in effect: that excludes an `enabled_by` parameter and admits a
    /// `disabled_by` one.
    pub fn admits(&self, bound: Option<&Value>) -> bool {
        let holds = bound.is_some_and(|bound| self.condition.holds(bound));
        match self.sense {
            Sense::EnabledBy => holds,
            Sense::DisabledBy => !holds,
        }
    }

    fn setting(&self) -> String {
        let param = self.condition.param();
        match (&self.condition, self.sense) {
            (Condition::Switch(_), Sense::EnabledBy) => format!("{param} to true"),
            (Condition::Switch(_), Sense::DisabledBy) => format!("{param} to false"),
            (Condition::Choice { value, .. }, Sense::EnabledBy) => format!("{param} to {value:?}"),
            (Condition::Choice { value, .. }, Sense::DisabledBy) => {
                format!("{param} to something other than {value:?}")
            }
        }
    }
}

/// Whether one parameter is in effect, walking only its own gate chain.
pub fn takes<'a>(
    name: &str,
    gate_of: impl Fn(&str) -> Option<&'a Gate>,
    bound: impl Fn(&str) -> Option<Value>,
) -> bool {
    let mut chain = Vec::new();
    let mut current = name;
    while let Some(gate) = gate_of(current) {
        if chain.contains(&current) {
            return false;
        }
        chain.push(current);
        current = gate.condition.param();
    }
    let mut in_effect = true;
    for param_name in chain.into_iter().rev() {
        let Some(gate) = gate_of(param_name) else {
            return false;
        };
        let value = in_effect.then(|| bound(gate.condition.param())).flatten();
        in_effect = gate.admits(value.as_ref());
    }
    in_effect
}

#[derive(Clone, Copy)]
enum State {
    Visiting,
    Cyclic,
    Taken(bool),
}

/// Every gated parameter's gate, by parameter name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Gates(BTreeMap<String, Gate>);

impl Gates {
    pub fn new(gates: impl IntoIterator<Item = (String, Gate)>) -> Self {
        Gates(gates.into_iter().collect())
    }

    /// The gates a params JSON Schema declares.
    pub fn of_schema(schema: &Value) -> Self {
        Gates::new(
            schema
                .get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(name, property)| Some((name.clone(), Gate::of_property(property)?))),
        )
    }

    pub fn get(&self, name: &str) -> Option<&Gate> {
        self.0.get(name)
    }

    /// A chain of gates that leads back to where it started, as the parameter names along it,
    /// beginning and ending with the same one.
    pub fn cycle(&self) -> Option<Vec<String>> {
        let mut settled = BTreeSet::new();
        for start in self.0.keys() {
            let mut path: Vec<&str> = Vec::new();
            let mut current = start.as_str();
            while let Some(gate) = self.0.get(current) {
                if settled.contains(current) {
                    break;
                }
                if let Some(at) = path.iter().position(|name| *name == current) {
                    let mut cycle: Vec<String> =
                        path[at..].iter().map(|n| (*n).to_owned()).collect();
                    cycle.push(current.to_owned());
                    return Some(cycle);
                }
                path.push(current);
                current = gate.condition.param();
            }
            settled.extend(path.into_iter().map(str::to_owned));
        }
        None
    }

    /// Which parameters a launch takes. `bound` is what a parameter binds when it is taken: the
    /// supplied value, else its default. A parameter on or behind a gate cycle is not taken.
    pub fn in_effect(&self, bound: impl Fn(&str) -> Option<Value>) -> InEffect<'_> {
        fn resolve<'a>(
            name: &'a str,
            gates: &'a Gates,
            bound: &impl Fn(&str) -> Option<Value>,
            states: &mut BTreeMap<&'a str, State>,
            values: &mut BTreeMap<String, Value>,
        ) -> State {
            if let Some(&state) = states.get(name) {
                return match state {
                    State::Visiting => State::Cyclic,
                    other => other,
                };
            }
            let Some(gate) = gates.0.get(name) else {
                return State::Taken(true);
            };
            states.insert(name, State::Visiting);
            let param = gate.condition.param();
            let next = match resolve(param, gates, bound, states, values) {
                State::Cyclic | State::Visiting => State::Cyclic,
                State::Taken(parent_in_effect) => {
                    let value = if parent_in_effect {
                        if !values.contains_key(param)
                            && let Some(v) = bound(param)
                        {
                            values.insert(param.to_owned(), v);
                        }
                        values.get(param)
                    } else {
                        None
                    };
                    State::Taken(gate.admits(value))
                }
            };
            states.insert(name, next);
            next
        }

        let mut states = BTreeMap::new();
        let mut values = BTreeMap::new();
        for name in self.0.keys() {
            resolve(name, self, &bound, &mut states, &mut values);
        }
        let out = states
            .into_iter()
            .filter(|(_, state)| !matches!(state, State::Taken(true)))
            .map(|(name, _)| name.to_owned())
            .collect();
        InEffect {
            gates: self,
            values,
            out,
        }
    }
}

/// The outcome of [`Gates::in_effect`] for one launch.
#[derive(Debug)]
pub struct InEffect<'a> {
    gates: &'a Gates,
    values: BTreeMap<String, Value>,
    out: BTreeSet<String>,
}

impl InEffect<'_> {
    pub fn takes(&self, name: &str) -> bool {
        !self.out.contains(name)
    }

    /// Why a parameter is not taken, and what would take it; `None` when it is taken.
    pub fn refusal(&self, name: &str) -> Option<Refusal> {
        if self.takes(name) {
            return None;
        }
        let first = self.gates.get(name)?;
        let gate = first.condition.param().to_owned();
        let state = match (self.takes(&gate), self.values.get(&gate)) {
            (true, Some(value)) => format!("is {value}"),
            (true, None) => "is not set".to_owned(),
            (false, _) => "is not in effect".to_owned(),
        };
        let mut settings = vec![first.setting()];
        let mut current = gate.as_str();
        while !self.takes(current) && settings.len() <= self.gates.0.len() {
            let Some(gate) = self.gates.get(current) else {
                break;
            };
            settings.push(gate.setting());
            current = gate.condition.param();
        }
        settings.reverse();
        Some(Refusal {
            gate,
            state,
            admit: format!("set {}", settings.join(" and ")),
        })
    }
}

/// A supplied parameter's gate does not admit it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The parameter that gates it.
    pub gate: String,
    /// What that parameter binds now, as `is <value>` or `is not in effect`.
    pub state: String,
    /// The settings that would admit it, as `set <param> to <value> and ...`.
    pub admit: String,
}

#[cfg(test)]
mod tests {
    use crate::plan::starlark::gate::*;

    fn backport() -> Gates {
        Gates::new([
            (
                "auto".to_owned(),
                Gate {
                    sense: Sense::EnabledBy,
                    condition: Condition::Choice {
                        param: "change_type".into(),
                        value: "bugfix".into(),
                    },
                },
            ),
            (
                "release".to_owned(),
                Gate {
                    sense: Sense::DisabledBy,
                    condition: Condition::Switch("auto".into()),
                },
            ),
            (
                "note".to_owned(),
                Gate {
                    sense: Sense::EnabledBy,
                    condition: Condition::Switch("auto".into()),
                },
            ),
        ])
    }

    #[test]
    fn an_excluded_gate_excludes_its_enabled_by_params_and_admits_its_disabled_by_params() {
        let gates = backport();
        let feature = gates.in_effect(|name| match name {
            "change_type" => Some(Value::from("feature")),
            "auto" => Some(Value::Bool(true)),
            _ => None,
        });
        assert!(!feature.takes("auto"));
        assert!(feature.takes("release"));
        assert!(!feature.takes("note"));
        assert_eq!(
            feature.refusal("note"),
            Some(Refusal {
                gate: "auto".into(),
                state: "is not in effect".into(),
                admit: "set change_type to \"bugfix\" and auto to true".into(),
            })
        );
        let bugfix = gates.in_effect(|name| match name {
            "change_type" => Some(Value::from("bugfix")),
            "auto" => Some(Value::Bool(true)),
            _ => None,
        });
        assert!(bugfix.takes("auto") && bugfix.takes("note"));
        assert_eq!(
            bugfix.refusal("release"),
            Some(Refusal {
                gate: "auto".into(),
                state: "is true".into(),
                admit: "set auto to false".into(),
            })
        );
    }

    #[test]
    fn a_gate_cycle_is_named_and_excludes_every_param_on_or_behind_it() {
        let switch = |by: &str| Gate {
            sense: Sense::DisabledBy,
            condition: Condition::Switch(by.into()),
        };
        let gates = Gates::new([
            ("0_before".to_owned(), switch("a")),
            ("a".to_owned(), switch("b")),
            ("b".to_owned(), switch("c")),
            ("c".to_owned(), switch("a")),
            ("d".to_owned(), switch("e")),
            ("z_after".to_owned(), switch("a")),
        ]);
        assert_eq!(
            gates.cycle(),
            Some(vec!["a".into(), "b".into(), "c".into(), "a".into()])
        );
        let effect = gates.in_effect(|_| Some(Value::Bool(false)));
        for name in ["0_before", "a", "b", "c", "z_after"] {
            assert!(!effect.takes(name), "{name}");
            assert!(!takes(name, |n| gates.get(n), |_| Some(Value::Bool(false))));
        }
        assert!(effect.takes("d"));
        assert!(takes("d", |n| gates.get(n), |_| Some(Value::Bool(false))));
    }

    #[test]
    fn an_unset_gate_in_effect_reports_not_set() {
        let gates = Gates::new([(
            "branch".to_owned(),
            Gate {
                sense: Sense::EnabledBy,
                condition: Condition::Switch("override".into()),
            },
        )]);
        let effect = gates.in_effect(|_| None);
        assert_eq!(
            effect.refusal("branch"),
            Some(Refusal {
                gate: "override".into(),
                state: "is not set".into(),
                admit: "set override to true".into(),
            })
        );
    }

    #[test]
    fn a_condition_round_trips_as_a_name_or_a_one_entry_table() {
        for json in [
            serde_json::json!("auto"),
            serde_json::json!({"change_type": "bugfix"}),
        ] {
            let condition: Condition = serde_json::from_value(json.clone()).expect("reads");
            assert_eq!(serde_json::to_value(&condition).expect("writes"), json);
        }
        assert!(
            serde_json::from_value::<Condition>(serde_json::json!({"a": "x", "b": "y"})).is_err()
        );
    }
}
