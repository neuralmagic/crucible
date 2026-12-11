//! Execution paths: the name of one execution of a task, one component per frame from the root.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;

use crate::session::PlanTaskWire;

pub const BLOCK_KIND: &str = "block";
const SEPARATOR: &str = "/";
const DIR_SEPARATOR: &str = "%2F";
const ROUND_PREFIX: &str = "round-";

/// The bracketed part of a component: an item of a mapped task or block, or a round.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Item(String),
    Round(u32),
}

impl Key {
    fn from_text(text: &str) -> Key {
        text.strip_prefix(ROUND_PREFIX)
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| *n > 0 && text == format!("{ROUND_PREFIX}{n}"))
            .map_or_else(|| Key::Item(text.to_owned()), Key::Round)
    }

    fn text(&self) -> Cow<'_, str> {
        match self {
            Key::Item(item) => Cow::Borrowed(item),
            Key::Round(n) => Cow::Owned(format!("{ROUND_PREFIX}{n}")),
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

/// One frame's part of a path: a declared name and, for an item or a round, its key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Component {
    pub name: String,
    pub key: Option<Key>,
}

impl Component {
    pub fn new(name: impl Into<String>) -> Component {
        Component {
            name: name.into(),
            key: None,
        }
    }

    pub fn keyed(name: impl Into<String>, key: Key) -> Component {
        Component {
            name: name.into(),
            key: Some(key),
        }
    }

    fn bare(&self) -> Component {
        Component::new(self.name.clone())
    }

    fn write(&self, out: &mut String, escaped: bool) {
        out.push_str(&self.name);
        if let Some(key) = &self.key {
            out.push('[');
            let text = key.text();
            if escaped {
                out.push_str(&escape_key(&text));
            } else {
                out.push_str(&text);
            }
            out.push(']');
        }
    }
}

impl fmt::Display for Component {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        self.write(&mut out, false);
        f.write_str(&out)
    }
}

/// The path of one execution, such as `search[round-2]/screen[cfg-a]/trial`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskPath {
    above: Vec<Component>,
    own: Component,
}

/// Why a path or a capture directory did not read as a path.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PathError {
    #[error("path {path:?} has an empty component")]
    EmptyComponent { path: String },
    #[error("path {path:?} has an empty key")]
    EmptyKey { path: String },
    #[error("{component:?} in path {path:?} opens a key it does not close")]
    UnclosedKey { path: String, component: String },
    #[error("block {block:?} in path {path:?} has a key holding `[`")]
    BracketInKey { path: String, block: String },
    #[error("block {block:?} in path {path:?} is followed by neither a key nor a separator")]
    MissingSeparator { path: String, block: String },
    #[error("{task:?} in path {path:?} is not a block, so nothing follows it but its key")]
    NotABlock { path: String, task: String },
}

impl TaskPath {
    pub fn new(mut components: Vec<Component>) -> Option<TaskPath> {
        let own = components.pop()?;
        Some(TaskPath {
            above: components,
            own,
        })
    }

    pub fn root(component: Component) -> TaskPath {
        TaskPath {
            above: Vec::new(),
            own: component,
        }
    }

    pub fn child(&self, component: Component) -> TaskPath {
        TaskPath {
            above: self.components().cloned().collect(),
            own: component,
        }
    }

    pub fn components(&self) -> impl Iterator<Item = &Component> {
        self.above.iter().chain(std::iter::once(&self.own))
    }

    pub fn last(&self) -> &Component {
        &self.own
    }

    pub fn parse(raw: &str, is_block: impl Fn(&str) -> bool) -> Result<TaskPath, PathError> {
        read(raw, SEPARATOR, &is_block)
    }

    pub fn from_dir_name(
        dir: &str,
        is_block: impl Fn(&str) -> bool,
    ) -> Result<TaskPath, PathError> {
        read(dir, DIR_SEPARATOR, &is_block)
    }

    pub fn template(&self) -> TaskPath {
        TaskPath {
            above: self.above.iter().map(Component::bare).collect(),
            own: self.own.bare(),
        }
    }

    pub fn parent(&self) -> Option<TaskPath> {
        TaskPath::new(self.above.clone())
    }

    pub fn covering(&self) -> Vec<TaskPath> {
        let mut covering = Vec::new();
        if self.own.key.is_some() {
            covering.push(self.unkeyed());
        }
        let mut above = self.parent();
        while let Some(path) = above {
            above = path.parent();
            if path.own.key.is_some() {
                let unkeyed = path.unkeyed();
                covering.push(path);
                covering.push(unkeyed);
            } else {
                covering.push(path);
            }
        }
        covering
    }

    pub fn dir_name(&self) -> String {
        self.joined(DIR_SEPARATOR, true)
    }

    fn unkeyed(&self) -> TaskPath {
        TaskPath {
            above: self.above.clone(),
            own: self.own.bare(),
        }
    }

    fn joined(&self, separator: &str, escaped: bool) -> String {
        let mut out = String::new();
        for (at, component) in self.components().enumerate() {
            if at > 0 {
                out.push_str(separator);
            }
            component.write(&mut out, escaped);
        }
        out
    }
}

impl fmt::Display for TaskPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.joined(SEPARATOR, false))
    }
}

fn read(
    raw: &str,
    separator: &str,
    is_block: &dyn Fn(&str) -> bool,
) -> Result<TaskPath, PathError> {
    let escaped = separator == DIR_SEPARATOR;
    let key_of = |text: &str| {
        if escaped {
            Key::from_text(&unescape_key(text))
        } else {
            Key::from_text(text)
        }
    };
    let path = || raw.to_owned();
    let mut components = Vec::new();
    let mut template = String::new();
    let mut rest = raw;
    loop {
        let end = [rest.find('['), rest.find(separator)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if name.is_empty() {
            return Err(PathError::EmptyComponent { path: path() });
        }
        if !template.is_empty() {
            template.push_str(SEPARATOR);
        }
        template.push_str(name);
        if is_block(&template) {
            let mut after = &rest[end..];
            let mut key = None;
            if let Some(open) = after.strip_prefix('[') {
                let Some(close) = open.find(']') else {
                    return Err(PathError::UnclosedKey {
                        path: path(),
                        component: template,
                    });
                };
                let text = &open[..close];
                if text.is_empty() {
                    return Err(PathError::EmptyKey { path: path() });
                }
                if text.contains('[') {
                    return Err(PathError::BracketInKey {
                        path: path(),
                        block: template,
                    });
                }
                key = Some(key_of(text));
                after = &open[close + 1..];
            }
            let component = Component {
                name: name.to_owned(),
                key,
            };
            if after.is_empty() {
                return Ok(TaskPath {
                    above: components,
                    own: component,
                });
            }
            components.push(component);
            match after.strip_prefix(separator) {
                Some(next) => rest = next,
                None => {
                    return Err(PathError::MissingSeparator {
                        path: path(),
                        block: template,
                    });
                }
            }
            continue;
        }
        let (name, key) = match rest.split_once('[') {
            None => (rest, None),
            Some((name, tail)) => match tail.strip_suffix(']') {
                Some("") => {
                    return Err(PathError::EmptyKey { path: path() });
                }
                Some(text) => (name, Some(key_of(text))),
                None => {
                    return Err(PathError::UnclosedKey {
                        path: path(),
                        component: template,
                    });
                }
            },
        };
        if name.contains(separator) {
            return Err(PathError::NotABlock {
                path: path(),
                task: template,
            });
        }
        return Ok(TaskPath {
            above: components,
            own: Component {
                name: name.to_owned(),
                key,
            },
        });
    }
}

/// The template paths of a plan's blocks, which a reader needs to split a path into components.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Blocks(BTreeSet<String>);

impl Blocks {
    pub fn contains(&self, template: &str) -> bool {
        self.0.contains(template)
    }

    pub fn parse(&self, raw: &str) -> Result<TaskPath, PathError> {
        TaskPath::parse(raw, |template| self.contains(template))
    }

    pub fn from_dir_name(&self, dir: &str) -> Result<TaskPath, PathError> {
        TaskPath::from_dir_name(dir, |template| self.contains(template))
    }

    pub fn from_admitted(tasks: &[PlanTaskWire], nested: &[PlanTaskWire]) -> Blocks {
        Blocks(
            tasks
                .iter()
                .chain(nested)
                .filter(|task| task.kind == BLOCK_KIND)
                .map(|task| task.name.clone())
                .collect(),
        )
    }
}

impl FromIterator<TaskPath> for Blocks {
    fn from_iter<I: IntoIterator<Item = TaskPath>>(blocks: I) -> Self {
        Blocks(
            blocks
                .into_iter()
                .map(|block| block.template().to_string())
                .collect(),
        )
    }
}

pub fn count_spend<'a>(rows: impl IntoIterator<Item = (&'a str, f64)>, blocks: &Blocks) -> f64 {
    let rows: Vec<(Option<TaskPath>, f64)> = rows
        .into_iter()
        .map(|(name, cost)| (blocks.parse(name).ok(), cost))
        .collect();
    let written: BTreeSet<&TaskPath> = rows.iter().filter_map(|(path, _)| path.as_ref()).collect();
    rows.iter()
        .filter(|(path, _)| {
            path.as_ref().is_none_or(|path| {
                !path
                    .covering()
                    .iter()
                    .any(|covering| written.contains(covering))
            })
        })
        .map(|(_, cost)| cost)
        .sum()
}

/// What [`escape_key`] writes for each character it escapes; `.` only where it leads the key.
const KEY_ESCAPES: [(char, &str); 5] = [
    ('%', "%25"),
    ('/', "%2F"),
    ('\\', "%5C"),
    ('\0', "%00"),
    ('.', "%2E"),
];

/// A fan-out key as part of one path component. `%`, `/`, `\`, NUL, and a leading `.` become
/// `%25`, `%2F`, `%5C`, `%00`, and `%2E`; every other character is kept. Every `%` in the result
/// starts an escape, so two keys never escape to the same text.
pub fn escape_key(key: &str) -> Cow<'_, str> {
    if !key.starts_with('.') && !key.contains(['%', '/', '\\', '\0']) {
        return Cow::Borrowed(key);
    }
    let mut escaped = String::with_capacity(key.len() + 6);
    for (at, c) in key.char_indices() {
        match KEY_ESCAPES.iter().find(|(raw, _)| *raw == c) {
            Some((_, escape)) if c != '.' || at == 0 => escaped.push_str(escape),
            _ => escaped.push(c),
        }
    }
    Cow::Owned(escaped)
}

/// Undo [`escape_key`]. Every `%` it wrote starts one of [`KEY_ESCAPES`], so reading them left to
/// right recovers the key exactly.
pub fn unescape_key(escaped: &str) -> Cow<'_, str> {
    if !escaped.contains('%') {
        return Cow::Borrowed(escaped);
    }
    let mut key = String::with_capacity(escaped.len());
    let mut rest = escaped;
    while let Some(at) = rest.find('%') {
        key.push_str(&rest[..at]);
        let tail = &rest[at..];
        match KEY_ESCAPES
            .iter()
            .find(|(_, escape)| tail.starts_with(escape))
        {
            Some((raw, escape)) => {
                key.push(*raw);
                rest = &tail[escape.len()..];
            }
            None => {
                key.push('%');
                rest = &tail[1..];
            }
        }
    }
    key.push_str(rest);
    Cow::Owned(key)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::path::{
        Blocks, Component, Key, PathError, TaskPath, count_spend, escape_key, unescape_key,
    };
    use crate::session::PlanTaskWire;

    fn blocks(templates: &[&str]) -> Blocks {
        templates
            .iter()
            .map(|template| path(template.split('/').map(Component::new).collect()))
            .collect()
    }

    fn nested() -> Blocks {
        let flat = Blocks::default();
        [
            flat.parse("search").unwrap(),
            TaskPath::root(Component::new("search")).child(Component::new("screen")),
        ]
        .into_iter()
        .collect()
    }

    fn item(name: &str, key: &str) -> Component {
        Component::keyed(name, Key::Item(key.into()))
    }

    fn round(name: &str, n: u32) -> Component {
        Component::keyed(name, Key::Round(n))
    }

    fn path(components: Vec<Component>) -> TaskPath {
        TaskPath::new(components).unwrap()
    }

    #[test]
    fn a_path_with_no_blocks_reads_as_one_component() {
        let flat = Blocks::default();
        for (raw, own) in [
            ("audit", Component::new("audit")),
            ("audit[alpha]", item("audit", "alpha")),
            ("fix[round-2]", round("fix", 2)),
            ("audit[src/main.rs]", item("audit", "src/main.rs")),
            ("audit[a]b]", item("audit", "a]b")),
            ("audit[50%zz]", item("audit", "50%zz")),
            ("x[round-0]", item("x", "round-0")),
            ("x[round-02]", item("x", "round-02")),
            ("x[round-+2]", item("x", "round-+2")),
            ("x[round-]", item("x", "round-")),
            ("review-1.final", Component::new("review-1.final")),
        ] {
            let parsed = flat.parse(raw).unwrap();
            assert_eq!(parsed, TaskPath::root(own.clone()), "{raw}");
            assert_eq!(parsed.to_string(), raw);
            assert_eq!(parsed.last(), &own);
            assert_eq!(parsed.parent(), None);
            assert_eq!(TaskPath::parse(raw, |_| false), Ok(parsed));
        }
    }

    #[test]
    fn a_malformed_path_is_refused_naming_what_is_wrong() {
        let flat = Blocks::default();
        assert_eq!(
            flat.parse(""),
            Err(PathError::EmptyComponent { path: "".into() })
        );
        assert_eq!(
            flat.parse("[a]"),
            Err(PathError::EmptyComponent { path: "[a]".into() })
        );
        assert_eq!(
            flat.parse("a/b"),
            Err(PathError::NotABlock {
                path: "a/b".into(),
                task: "a".into()
            })
        );
        assert_eq!(
            flat.parse("a[b"),
            Err(PathError::UnclosedKey {
                path: "a[b".into(),
                component: "a".into()
            })
        );
        assert_eq!(
            flat.parse("a[b]c"),
            Err(PathError::UnclosedKey {
                path: "a[b]c".into(),
                component: "a".into()
            })
        );
        assert_eq!(
            flat.parse("a[]"),
            Err(PathError::EmptyKey { path: "a[]".into() })
        );
        let nested = nested();
        for (raw, error) in [
            (
                "search[round-2",
                PathError::UnclosedKey {
                    path: "search[round-2".into(),
                    component: "search".into(),
                },
            ),
            (
                "search[a[b]/x",
                PathError::BracketInKey {
                    path: "search[a[b]/x".into(),
                    block: "search".into(),
                },
            ),
            (
                "search[r]x",
                PathError::MissingSeparator {
                    path: "search[r]x".into(),
                    block: "search".into(),
                },
            ),
            (
                "search[]/x",
                PathError::EmptyKey {
                    path: "search[]/x".into(),
                },
            ),
            (
                "search/",
                PathError::EmptyComponent {
                    path: "search/".into(),
                },
            ),
            (
                "search//a",
                PathError::EmptyComponent {
                    path: "search//a".into(),
                },
            ),
            (
                "search[r]/a/b",
                PathError::NotABlock {
                    path: "search[r]/a/b".into(),
                    task: "search/a".into(),
                },
            ),
            (
                "screen/trial",
                PathError::NotABlock {
                    path: "screen/trial".into(),
                    task: "screen".into(),
                },
            ),
        ] {
            assert_eq!(nested.parse(raw), Err(error), "{raw}");
        }
        assert!(
            PathError::NotABlock {
                path: "a/b".into(),
                task: "a".into()
            }
            .to_string()
            .contains("\"a\"")
        );
    }

    #[test]
    fn a_path_through_blocks_splits_at_each_block_and_prints_back() {
        let nested = nested();
        for (raw, expected) in [
            ("search", path(vec![Component::new("search")])),
            ("search[round-2]", path(vec![round("search", 2)])),
            (
                "search[round-2]/screen[cfg-a]/trial",
                path(vec![
                    round("search", 2),
                    item("screen", "cfg-a"),
                    Component::new("trial"),
                ]),
            ),
            (
                "search[round-1]/screen[cfg/a]",
                path(vec![round("search", 1), item("screen", "cfg/a")]),
            ),
            (
                "search[round-1]/audit[src/main.rs]",
                path(vec![round("search", 1), item("audit", "src/main.rs")]),
            ),
            (
                "search/screen/trial[x]y]",
                path(vec![
                    Component::new("search"),
                    Component::new("screen"),
                    item("trial", "x]y"),
                ]),
            ),
            (
                "search[round-3]/fix[round-2]",
                path(vec![round("search", 3), round("fix", 2)]),
            ),
        ] {
            let parsed = nested.parse(raw).unwrap();
            assert_eq!(parsed, expected, "{raw}");
            assert_eq!(parsed.to_string(), raw);
            assert_eq!(nested.parse(&parsed.to_string()), Ok(parsed));
        }
    }

    #[test]
    fn the_names_a_reader_asks_about_are_template_paths() {
        let asked = std::cell::RefCell::new(Vec::new());
        let parsed = TaskPath::parse("search[round-2]/screen[cfg-a]/trial[k]", |template| {
            asked.borrow_mut().push(template.to_owned());
            template == "search" || template == "search/screen"
        })
        .unwrap();
        assert_eq!(
            asked.into_inner(),
            ["search", "search/screen", "search/screen/trial"]
        );
        assert_eq!(parsed.template().to_string(), "search/screen/trial");
    }

    #[test]
    fn a_round_key_is_a_canonical_positive_number() {
        assert_eq!(Key::Round(1).to_string(), "round-1");
        assert_eq!(Key::Item("alpha".into()).to_string(), "alpha");
        let flat = Blocks::default();
        assert_eq!(
            flat.parse("x[round-12]").unwrap().last().key,
            Some(Key::Round(12))
        );
        assert_eq!(
            flat.parse("x[round-4294967296]").unwrap().last().key,
            Some(Key::Item("round-4294967296".into()))
        );
    }

    #[test]
    fn an_item_spelled_as_a_round_reads_back_as_that_round() {
        let p = TaskPath::root(item("audit", "round-3"));
        assert_eq!(p.to_string(), "audit[round-3]");
        assert_eq!(
            Blocks::default().parse(&p.to_string()).unwrap().last().key,
            Some(Key::Round(3))
        );
    }

    #[test]
    fn template_parent_and_children_follow_the_components() {
        let p = nested()
            .parse("search[round-2]/screen[cfg-a]/trial")
            .unwrap();
        assert_eq!(p.template().to_string(), "search/screen/trial");
        assert_eq!(
            p.parent().unwrap().to_string(),
            "search[round-2]/screen[cfg-a]"
        );
        assert_eq!(
            p.parent().unwrap().parent().unwrap().to_string(),
            "search[round-2]"
        );
        assert_eq!(p.parent().unwrap().parent().unwrap().parent(), None);
        assert_eq!(p.components().count(), 3);
        assert_eq!(p.parent().unwrap().child(Component::new("trial")), p);
        assert_eq!(TaskPath::new(Vec::new()), None);
        let root = TaskPath::root(item("audit", "a"));
        assert_eq!(root.template().to_string(), "audit");
        assert_eq!(root.components().collect::<Vec<_>>(), [&item("audit", "a")]);
    }

    #[test]
    fn covering_rows_drop_trailing_components_or_the_last_key_or_both() {
        let nested = nested();
        let covering = |raw: &str| -> Vec<String> {
            nested
                .parse(raw)
                .unwrap()
                .covering()
                .iter()
                .map(TaskPath::to_string)
                .collect()
        };
        assert_eq!(covering("search[round-2]/a"), ["search[round-2]", "search"]);
        assert_eq!(
            covering("search[round-2]/screen[cfg-a]/trial"),
            [
                "search[round-2]/screen[cfg-a]",
                "search[round-2]/screen",
                "search[round-2]",
                "search",
            ]
        );
        assert_eq!(
            covering("search[round-2]/screen[cfg-a]/trial[k]"),
            [
                "search[round-2]/screen[cfg-a]/trial",
                "search[round-2]/screen[cfg-a]",
                "search[round-2]/screen",
                "search[round-2]",
                "search",
            ]
        );
        assert_eq!(covering("search/a"), ["search"]);
        assert_eq!(covering("search[round-1]"), ["search"]);
        assert_eq!(covering("audit[alpha]"), ["audit"]);
        assert_eq!(covering("fix[round-2]"), ["fix"]);
        assert!(covering("search").is_empty());
        assert!(covering("audit").is_empty());
    }

    #[test]
    fn spend_counts_a_row_only_while_no_row_covering_it_is_written() {
        let flat = Blocks::default();
        let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(near(count_spend([("a", 0.1), ("b", 0.2)], &flat), 0.3));
        assert!(near(
            count_spend([("audit[a]", 0.1), ("audit[b]", 0.2)], &flat),
            0.3
        ));
        assert!(near(
            count_spend(
                [("audit[a]", 0.1), ("audit[b]", 0.2), ("audit", 0.3)],
                &flat
            ),
            0.3
        ));
        let revise = [
            ("author[round-1]", 0.1),
            ("repro[round-1]", 0.1),
            ("author[round-2]", 0.1),
            ("repro[round-2]", 0.1),
        ];
        assert!(near(count_spend(revise, &flat), 0.4));
        assert!(near(
            count_spend(revise.into_iter().chain([("author", 0.2)]), &flat),
            0.4
        ));
        assert!(near(
            count_spend(
                revise.into_iter().chain([("author", 0.2), ("repro", 0.2)]),
                &flat
            ),
            0.4
        ));
        let nested = nested();
        let first_round = [
            ("search[round-1]/a", 0.1),
            ("search[round-1]/screen[x]/trial", 0.2),
            ("search[round-1]/screen[y]/trial", 0.4),
        ];
        assert!(near(count_spend(first_round, &nested), 0.7));
        let item_folded = first_round
            .into_iter()
            .chain([("search[round-1]/screen[x]", 0.2)]);
        assert!(near(count_spend(item_folded, &nested), 0.7));
        let node_folded = first_round.into_iter().chain([
            ("search[round-1]/screen[x]", 0.2),
            ("search[round-1]/screen[y]", 0.4),
            ("search[round-1]/screen", 0.6),
        ]);
        assert!(near(count_spend(node_folded, &nested), 0.7));
        let round_folded = first_round
            .into_iter()
            .chain([("search[round-1]", 0.7), ("search[round-2]/a", 0.1)]);
        assert!(near(count_spend(round_folded, &nested), 0.8));
        let loop_folded = first_round.into_iter().chain([
            ("search[round-1]", 0.7),
            ("search[round-2]/a", 0.1),
            ("search[round-2]", 0.1),
            ("search", 0.8),
        ]);
        assert!(near(count_spend(loop_folded, &nested), 0.8));
        assert!(
            near(
                count_spend([("search[round-1", 0.5), ("search", 0.1)], &nested),
                0.6
            ),
            "a row that does not read as a path is counted on its own"
        );
        assert!(
            near(count_spend([("a/b", 0.5), ("a", 0.1)], &flat), 0.6),
            "without the block, a/b names nothing a covers"
        );
        assert!(near(
            count_spend([("a/b", 0.5), ("a", 0.1)], &blocks(&["a"])),
            0.1
        ));
        assert_eq!(count_spend([], &flat), 0.0);
    }

    #[test]
    fn blocks_hold_template_paths() {
        let held: Blocks = [nested().parse("search[round-2]/screen[x]").unwrap()]
            .into_iter()
            .collect();
        assert!(held.contains("search/screen"));
        assert!(!held.contains("search/screen[x]"));
        assert!(!held.contains("search"));
        assert_eq!(blocks(&["search", "search/screen"]), nested());
    }

    const TRICKY_KEYS: [&str; 14] = [
        "a", "a/b", "a%2Fb", "%2F", "/", ".", "..", ".a", "a.b", "%", "%zz", "a\\b", "nul\0",
        "round-1",
    ];

    fn every_path() -> Vec<TaskPath> {
        let mut paths = Vec::new();
        for key in TRICKY_KEYS {
            let key = Key::Item(key.into());
            paths.push(TaskPath::root(Component::keyed("audit", key.clone())));
            paths.push(TaskPath::root(Component::keyed("search", key.clone())));
            for (n, inner) in TRICKY_KEYS.iter().enumerate() {
                let inner = Key::Item((*inner).into());
                let outer = TaskPath::root(Component::keyed("search", key.clone()));
                paths.push(outer.child(Component::keyed("audit", inner.clone())));
                paths.push(outer.child(Component::keyed("screen", inner.clone())));
                paths.push(
                    outer
                        .child(Component::keyed("screen", inner))
                        .child(Component::keyed(
                            "trial",
                            Key::Round(u32::try_from(n).unwrap() + 1),
                        )),
                );
            }
        }
        paths.push(TaskPath::root(Component::new("search")));
        paths
    }

    #[test]
    fn a_directory_is_one_component_that_reads_back_as_its_path() {
        let nested = nested();
        let mut dirs = BTreeSet::new();
        for p in every_path() {
            let dir = p.dir_name();
            assert!(!dir.contains(['/', '\\', '\0']), "{dir}");
            assert!(!dir.starts_with('.'), "{dir}");
            let read = nested.from_dir_name(&dir).unwrap();
            assert_eq!(read.to_string(), p.to_string(), "{dir}");
            assert_eq!(read.dir_name(), dir);
            assert!(dirs.insert(dir.clone()), "{p} shares {dir}");
        }
        assert_eq!(
            nested
                .parse("search[a/b]/screen[.]/trial")
                .unwrap()
                .dir_name(),
            "search[a%2Fb]%2Fscreen[%2E]%2Ftrial"
        );
    }

    #[test]
    fn a_root_directory_is_the_name_with_its_key_escaped() {
        let flat = Blocks::default();
        for (raw, dir) in [
            ("audit", "audit"),
            ("audit[alpha]", "audit[alpha]"),
            ("audit[llm-d/llm-d-router]", "audit[llm-d%2Fllm-d-router]"),
            ("audit[..]", "audit[%2E.]"),
            ("audit[50%]", "audit[50%25]"),
            ("fix[round-2]", "fix[round-2]"),
        ] {
            let p = flat.parse(raw).unwrap();
            assert_eq!(p.dir_name(), dir);
            assert_eq!(flat.from_dir_name(dir), Ok(p));
        }
        for dir in ["a%2Fb", "a%2Fb[k]"] {
            assert_eq!(
                flat.from_dir_name(dir),
                Err(PathError::NotABlock {
                    path: dir.into(),
                    task: "a".into()
                })
            );
        }
        let p = flat.from_dir_name("audit[50%zz]").unwrap();
        assert_eq!(
            p.last().key,
            Some(Key::Item("50%zz".into())),
            "a % that starts no escape is kept as written"
        );
        assert_eq!(p.dir_name(), "audit[50%25zz]");
    }

    #[test]
    fn every_short_key_escapes_to_text_of_its_own_and_back() {
        let alphabet = ['a', '%', '2', 'F', '5', 'C', '0', 'E', '/', '\\', '\0', '.'];
        let mut keys = vec![String::new()];
        let mut frontier = vec![String::new()];
        for _ in 0..4 {
            frontier = frontier
                .iter()
                .flat_map(|prefix| {
                    alphabet.iter().map(move |c| {
                        let mut key = prefix.clone();
                        key.push(*c);
                        key
                    })
                })
                .collect();
            keys.extend(frontier.iter().cloned());
        }
        let mut seen = std::collections::HashSet::new();
        for key in &keys {
            let escaped = escape_key(key);
            assert_eq!(unescape_key(&escaped), key.as_str(), "{key:?}");
            assert!(!escaped.contains(['/', '\\', '\0']), "{key:?}");
            assert!(!escaped.starts_with('.'), "{key:?}");
            assert!(
                escaped
                    .match_indices('%')
                    .all(|(at, _)| ["%25", "%2F", "%5C", "%00", "%2E"]
                        .iter()
                        .any(|e| escaped[at..].starts_with(e))),
                "{key:?} escaped to {escaped:?}"
            );
            assert!(seen.insert(escaped.into_owned()), "{key:?}");
        }
        assert_eq!(seen.len(), 1 + 12 + 144 + 1728 + 20736);
    }

    #[test]
    fn the_admitted_plan_names_its_blocks_at_every_depth() {
        let wire = |name: &str, kind: &str| PlanTaskWire {
            name: name.into(),
            kind: kind.into(),
            ..PlanTaskWire::default()
        };
        let blocks = Blocks::from_admitted(
            &[wire("search", "block"), wire("seed", "command")],
            &[
                wire("search/screen", "block"),
                wire("search/screen/trial", "agent"),
            ],
        );
        assert!(blocks.contains("search"));
        assert!(blocks.contains("search/screen"));
        assert!(!blocks.contains("seed"));
        assert!(!blocks.contains("search/screen/trial"));
        assert_eq!(blocks, nested());
    }
}
