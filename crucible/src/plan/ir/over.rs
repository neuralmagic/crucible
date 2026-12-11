//! The items a mapped task or block runs once per item of.

use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;

use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::plan::ir::{ItemKey, ItemKeyError, OutputField, OutputRef, TaskName};

/// What a mapped task runs over: a dependency's list field, a list the source gives, or a count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Over {
    Items(Vec<String>),
    Ref(OutputRef),
    Repeat(RepeatN),
}

/// `repeat(N)`, whose items are "1" through "N".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RepeatN {
    pub repeat: NonZeroU32,
}

/// The keys an `over` table may hold, before they are read as one form.
#[derive(Deserialize)]
struct OverTable {
    #[serde(default)]
    task: Option<TaskName>,
    #[serde(default)]
    field: Option<OutputField>,
    #[serde(default)]
    repeat: Option<NonZeroU32>,
}

struct OverVisitor;

impl<'de> Visitor<'de> for OverVisitor {
    type Value = Over;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of items, a table with `task` and `field`, or a table with `repeat`")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Over, A::Error> {
        Vec::<String>::deserialize(SeqAccessDeserializer::new(seq)).map(Over::Items)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Over, A::Error> {
        let table = OverTable::deserialize(MapAccessDeserializer::new(map))?;
        match table {
            OverTable {
                task: Some(task),
                field: Some(field),
                repeat: None,
            } => Ok(Over::Ref(OutputRef { task, field })),
            OverTable {
                task: None,
                field: None,
                repeat: Some(repeat),
            } => Ok(Over::Repeat(RepeatN { repeat })),
            OverTable {
                repeat: Some(_), ..
            } => Err(A::Error::custom(
                "`repeat` cannot be combined with `task` or `field`",
            )),
            OverTable { task: None, .. } => Err(A::Error::missing_field("task")),
            OverTable { field: None, .. } => Err(A::Error::missing_field("field")),
        }
    }
}

impl<'de> Deserialize<'de> for Over {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Over, D::Error> {
        deserializer.deserialize_any(OverVisitor)
    }
}

/// Why a given list cannot name a mapped task's instances.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GivenItemError {
    #[error("item {item:?}: {error}")]
    Key { item: String, error: ItemKeyError },
    #[error("item {item:?} is listed twice; two instances cannot share a key")]
    Repeated { item: String },
}

impl Over {
    pub fn reference(&self) -> Option<&OutputRef> {
        match self {
            Over::Ref(reference) => Some(reference),
            Over::Items(_) | Over::Repeat(_) => None,
        }
    }

    pub fn given(&self) -> Option<Result<Vec<ItemKey>, GivenItemError>> {
        match self {
            Over::Ref(_) => None,
            Over::Items(items) => {
                let mut seen = BTreeSet::new();
                Some(
                    items
                        .iter()
                        .map(|item| {
                            let key = ItemKey::new(item).map_err(|error| GivenItemError::Key {
                                item: item.clone(),
                                error,
                            })?;
                            if !seen.insert(item.as_str()) {
                                return Err(GivenItemError::Repeated { item: item.clone() });
                            }
                            Ok(key)
                        })
                        .collect(),
                )
            }
            Over::Repeat(n) => Some(
                (1..=n.repeat.get())
                    .map(|i| {
                        ItemKey::new(&i.to_string()).map_err(|error| GivenItemError::Key {
                            item: i.to_string(),
                            error,
                        })
                    })
                    .collect(),
            ),
        }
    }

    pub fn given_len(&self) -> Option<usize> {
        match self {
            Over::Ref(_) => None,
            Over::Items(items) => Some(items.len()),
            Over::Repeat(n) => usize::try_from(n.repeat.get()).ok(),
        }
    }
}

impl fmt::Display for Over {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Over::Ref(reference) => reference.fmt(f),
            Over::Items(items) => write!(f, "[{}]", items.join(", ")),
            Over::Repeat(n) => write!(f, "repeat({})", n.repeat),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::ir::over::{GivenItemError, Over, RepeatN};
    use crate::plan::ir::{ItemKeyError, OutputField, OutputRef};
    use std::num::NonZeroU32;

    fn reference() -> Over {
        Over::Ref(OutputRef {
            task: "scan".into(),
            field: OutputField("items".into()),
        })
    }

    #[test]
    fn a_reference_serializes_as_the_output_ref_it_holds() {
        let inner = serde_json::to_string(&OutputRef {
            task: "scan".into(),
            field: OutputField("items".into()),
        })
        .unwrap();
        assert_eq!(serde_json::to_string(&reference()).unwrap(), inner);
        assert_eq!(inner, r#"{"task":"scan","field":"items"}"#);
    }

    #[test]
    fn each_form_round_trips_through_json_and_toml() {
        let forms = [
            reference(),
            Over::Items(vec!["a".into(), "b".into()]),
            Over::Repeat(RepeatN {
                repeat: NonZeroU32::new(3).unwrap(),
            }),
        ];
        for over in forms {
            let json = serde_json::to_string(&over).unwrap();
            assert_eq!(serde_json::from_str::<Over>(&json).unwrap(), over, "{json}");
            #[derive(serde::Serialize, serde::Deserialize)]
            struct Holder {
                over: Over,
            }
            let toml = toml::to_string(&Holder { over: over.clone() }).unwrap();
            assert_eq!(
                toml::from_str::<Holder>(&toml).unwrap().over,
                over,
                "{toml}"
            );
        }
        assert_eq!(
            serde_json::from_str::<Over>(r#"["scan", "items"]"#).unwrap(),
            Over::Items(vec!["scan".into(), "items".into()])
        );
        assert_eq!(
            serde_json::to_string(&Over::Items(vec!["a".into()])).unwrap(),
            r#"["a"]"#
        );
        assert_eq!(
            serde_json::to_string(&Over::Repeat(RepeatN {
                repeat: NonZeroU32::new(2).unwrap()
            }))
            .unwrap(),
            r#"{"repeat":2}"#
        );
    }

    #[test]
    fn a_zero_repeat_does_not_parse() {
        assert!(serde_json::from_str::<Over>(r#"{"repeat":0}"#).is_err());
    }

    #[test]
    fn a_malformed_over_names_what_is_wrong_with_it() {
        let refused = |raw: &str| {
            serde_json::from_str::<Over>(raw)
                .expect_err(raw)
                .to_string()
        };
        for (raw, wanted) in [
            (r#"{"task":"scan"}"#, "missing field `field`"),
            (r#"{"field":"items"}"#, "missing field `task`"),
            (r#"{}"#, "missing field `task`"),
            (
                r#"{"task":"scan","field":"items","repeat":2}"#,
                "`repeat` cannot be combined with `task` or `field`",
            ),
            (r#"{"repeat":0}"#, "nonzero"),
            (r#"{"task":"scan","field":7}"#, "invalid type: integer `7`"),
            (r#"[1, 2]"#, "invalid type: integer `1`, expected a string"),
            (
                "7",
                "expected a list of items, a table with `task` and `field`, or a table with `repeat`",
            ),
            (
                r#""scan.items""#,
                "expected a list of items, a table with `task` and `field`, or a table with `repeat`",
            ),
        ] {
            let error = refused(raw);
            assert!(error.contains(wanted), "{raw}: {error}");
        }
        assert_eq!(
            serde_json::from_str::<Over>(r#"{"task":"scan","field":"items","note":"x"}"#).unwrap(),
            reference(),
            "an unknown key beside a reference is ignored, as it always was"
        );
        #[derive(Debug, serde::Deserialize)]
        struct Holder {
            over: Over,
        }
        let error = toml::from_str::<Holder>("over = { task = \"scan\" }\n")
            .map(|holder| holder.over)
            .expect_err("a reference without a field")
            .to_string();
        assert!(error.contains("missing field `field`"), "{error}");
    }

    #[test]
    fn given_items_are_keys_in_order_and_a_repeat_counts_from_one() {
        let keys = |over: &Over| -> Vec<String> {
            over.given()
                .unwrap()
                .unwrap()
                .iter()
                .map(|k| k.as_str().to_owned())
                .collect()
        };
        assert_eq!(keys(&Over::Items(vec!["b".into(), "a".into()])), ["b", "a"]);
        let three = Over::Repeat(RepeatN {
            repeat: NonZeroU32::new(3).unwrap(),
        });
        assert_eq!(keys(&three), ["1", "2", "3"]);
        assert_eq!(three.given_len(), Some(3));
        assert!(reference().given().is_none());
        assert_eq!(reference().given_len(), None);
    }

    #[test]
    fn a_given_list_refuses_empty_bracketed_and_repeated_items() {
        let refused = |items: &[&str]| {
            Over::Items(items.iter().map(|i| (*i).to_owned()).collect())
                .given()
                .unwrap()
                .unwrap_err()
        };
        assert_eq!(
            refused(&["a", ""]),
            GivenItemError::Key {
                item: String::new(),
                error: ItemKeyError::Empty
            }
        );
        assert!(matches!(
            refused(&["a[1]"]),
            GivenItemError::Key {
                error: ItemKeyError::Bracket { .. },
                ..
            }
        ));
        assert_eq!(
            refused(&["a", "b", "a"]),
            GivenItemError::Repeated { item: "a".into() }
        );
    }

    #[test]
    fn display_names_each_form() {
        assert_eq!(reference().to_string(), "scan.items");
        assert_eq!(
            Over::Items(vec!["a".into(), "b".into()]).to_string(),
            "[a, b]"
        );
        assert_eq!(
            Over::Repeat(RepeatN {
                repeat: NonZeroU32::new(4).unwrap()
            })
            .to_string(),
            "repeat(4)"
        );
    }
}
