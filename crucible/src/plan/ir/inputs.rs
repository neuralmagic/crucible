use crate::plan::ir::types::TaskName;
use std::collections::{BTreeMap, BTreeSet};

use crucible_contract::emits::FieldType;
use serde::{Deserialize, Serialize};

use crate::plan::ir::types::{OutputRef, RESERVED_INPUTS};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct InputName(String);

impl InputName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<InputName> for String {
    fn from(name: InputName) -> Self {
        name.0
    }
}

impl TryFrom<String> for InputName {
    type Error = InputError;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if name.is_empty()
            || name.len() > 64
            || !name.bytes().enumerate().all(|(i, c)| {
                c.is_ascii_alphabetic() || c == b'_' || (i > 0 && (c.is_ascii_digit() || c == b'-'))
            })
            || RESERVED_INPUTS.contains(&name.as_str())
        {
            return Err(InputError::Name { name });
        }
        Ok(Self(name))
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum InputError {
    #[error(
        "input name {name:?} must be 1 to 64 ASCII letters, digits, underscores or hyphens, start with a letter or underscore, and not name a reserved input"
    )]
    Name { name: String },
    #[error("input {name:?} selects {reference}, which must declare a typed output field; declared fields: {declared:?}{}", crate::plan::diag::hint(suggestion.as_deref()))]
    Field {
        name: String,
        reference: Box<OutputRef>,
        declared: Vec<String>,
        suggestion: Option<String>,
    },
    #[error("named inputs require an agent, command, or evaluate task; got {kind}")]
    Kind { kind: &'static str },
    #[error(
        "observe requires an isolated command naming independent main tasks or sibling isolated loops outside depends_on"
    )]
    Observation,
    #[error("named inputs require plan IR v2; version {version} cannot carry them")]
    Version { version: u32 },
}

#[derive(Clone, Debug, Default)]
pub enum InputDelivery {
    #[default]
    Legacy,
    Named(NamedInputs),
    Observed(BTreeSet<TaskName>),
}

#[derive(Clone, Debug, Default)]
pub struct NamedInputs {
    pub bindings: BTreeMap<InputName, OutputRef>,
    pub types: BTreeMap<InputName, FieldType>,
}

impl InputDelivery {
    pub fn named(bindings: BTreeMap<InputName, OutputRef>) -> Self {
        Self::Named(NamedInputs {
            bindings,
            types: BTreeMap::new(),
        })
    }

    pub fn is_legacy(&self) -> bool {
        !matches!(self, Self::Named(_))
    }

    pub fn is_default(&self) -> bool {
        matches!(self, Self::Legacy)
    }

    pub fn bindings(&self) -> impl Iterator<Item = (&InputName, &OutputRef)> {
        match self {
            Self::Legacy | Self::Observed(_) => None,
            Self::Named(named) => Some(&named.bindings),
        }
        .into_iter()
        .flat_map(|bindings| bindings.iter())
    }
}

impl Serialize for InputDelivery {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Legacy => serializer.serialize_none(),
            Self::Observed(tasks) => BTreeMap::from([("$observe", tasks)]).serialize(serializer),
            Self::Named(named) => named.bindings.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for InputDelivery {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Snapshot {
            #[serde(rename = "$observe")]
            tasks: BTreeSet<TaskName>,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Observed(Snapshot),
            Named(BTreeMap<InputName, OutputRef>),
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Observed(s) => Self::Observed(s.tasks),
            Wire::Named(bindings) => Self::named(bindings),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::ir::inputs::InputName;

    #[test]
    fn input_names_refuse_reserved_names_and_path_components() {
        for name in [
            "",
            "params",
            "history",
            "../secret",
            "/abs",
            "a/b",
            "a\\b",
            "1first",
        ] {
            assert!(InputName::try_from(name.to_owned()).is_err(), "{name}");
        }
        assert!(InputName::try_from("a".repeat(65)).is_err());
        assert!(InputName::try_from("selected_value-1".to_owned()).is_ok());
    }
}
