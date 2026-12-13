//! What a run's rows say about the frames of its blocks and mapped tasks, and how a view titles a block.

use std::collections::{BTreeMap, BTreeSet};

use crate::path::{Blocks, Key};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopStop {
    Condition,
    Rounds,
    Duration,
    Completed,
    ParentCompleted,
    ParentFailure,
    Failure,
    Budget,
    Time,
    Dispatch,
}

impl LoopStop {
    pub fn label(self) -> &'static str {
        match self {
            Self::Condition => "condition became false",
            Self::Rounds => "round limit reached",
            Self::Duration => "loop duration reached",
            Self::Completed => "body completed early",
            Self::ParentCompleted => "enclosing scope completed early",
            Self::ParentFailure => "enclosing scope failed",
            Self::Failure => "body failed",
            Self::Budget => "run cost ceiling reached",
            Self::Time => "run time ceiling reached",
            Self::Dispatch => "run dispatch ceiling reached",
        }
    }
}

/// The rounds a loop began and the items a mapped task or block began, read off execution paths.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Begun {
    pub rounds: u32,
    pub items: BTreeSet<String>,
}

pub fn begun<'a>(
    names: impl IntoIterator<Item = &'a str>,
    blocks: &Blocks,
) -> BTreeMap<String, Begun> {
    let mut out: BTreeMap<String, Begun> = BTreeMap::new();
    for name in names {
        let Ok(path) = blocks.parse(name) else {
            continue;
        };
        let mut template = String::new();
        for component in path.components() {
            if !template.is_empty() {
                template.push('/');
            }
            template.push_str(&component.name);
            match &component.key {
                Some(Key::Round(n)) => {
                    let entry = out.entry(template.clone()).or_default();
                    entry.rounds = entry.rounds.max(*n);
                }
                Some(Key::Item(item)) => {
                    out.entry(template.clone())
                        .or_default()
                        .items
                        .insert(item.clone());
                }
                None => {}
            }
        }
    }
    out
}

/// A loop as the admitted plan carries it on its block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopWire<'a> {
    pub block: &'a str,
    pub again: &'a str,
    pub rounds: Option<u32>,
    pub duration: &'a str,
}

impl LoopWire<'_> {
    pub fn label(&self, begun: Option<u32>) -> String {
        let again = self
            .again
            .strip_prefix(self.block)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(self.again);
        let count = match (begun, self.rounds) {
            (Some(begun), Some(rounds)) => Some(format!("{begun}/{rounds}")),
            (Some(begun), None) => Some(begun.to_string()),
            (None, Some(rounds)) => Some(format!("\u{2264}{rounds}")),
            (None, None) => None,
        };
        let duration = (!self.duration.is_empty()).then_some(self.duration);
        let bound: Vec<&str> = count.as_deref().into_iter().chain(duration).collect();
        match bound.is_empty() {
            true => again.to_owned(),
            false => format!("{again} {}", bound.join(" ")),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::frames::{Begun, LoopWire, begun};
    use crate::path::{Blocks, TaskPath};

    fn blocks() -> Blocks {
        [
            TaskPath::parse("search", |_| false).unwrap(),
            TaskPath::parse("search/screen", |t| t == "search").unwrap(),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn rounds_and_items_are_read_off_every_component_of_every_path() {
        let rows = [
            "setup",
            "search[round-1]/screen[a]/trial",
            "search[round-2]/screen[b]/trial",
            "search[round-2]/screen[a]",
            "fan[x/y]",
            "fan[z]",
            "fix[round-3]",
            "broken[",
        ];
        let begun = begun(rows, &blocks());
        assert_eq!(
            begun.get("search"),
            Some(&Begun {
                rounds: 2,
                items: Default::default()
            })
        );
        let screen = begun.get("search/screen").unwrap();
        assert_eq!(screen.rounds, 0);
        assert_eq!(
            screen.items.iter().map(String::as_str).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            begun["fan"].items.len(),
            2,
            "a key holding / stays one item"
        );
        assert_eq!(begun["fix"].rounds, 3, "a revise round counts on its task");
        assert!(!begun.contains_key("setup"));
        assert!(!begun.contains_key("search/screen/trial"));
        assert!(!begun.contains_key("broken"), "a malformed name is skipped");
    }

    #[test]
    fn a_loop_label_names_its_condition_then_its_bound_or_the_rounds_begun() {
        let looping = |rounds, duration| LoopWire {
            block: "search",
            again: "search/decide.go",
            rounds,
            duration,
        };
        assert_eq!(looping(Some(60), "").label(None), "decide.go \u{2264}60");
        assert_eq!(
            looping(Some(60), "8h").label(None),
            "decide.go \u{2264}60 8h"
        );
        assert_eq!(looping(None, "8h").label(None), "decide.go 8h");
        assert_eq!(looping(None, "").label(None), "decide.go");
        assert_eq!(looping(Some(60), "").label(Some(12)), "decide.go 12/60");
        assert_eq!(looping(None, "").label(Some(12)), "decide.go 12");
        assert_eq!(looping(Some(60), "8h").label(Some(2)), "decide.go 2/60 8h");
        let listed = LoopWire {
            block: "search",
            again: "search/decide.verdict in more|retry",
            rounds: Some(5),
            duration: "",
        };
        assert_eq!(listed.label(None), "decide.verdict in more|retry \u{2264}5");
    }
}
